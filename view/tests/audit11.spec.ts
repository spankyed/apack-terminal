import { beforeEach, describe, expect, it } from 'vitest'
import {
  CONTROL_STREAM_ID,
  FrameDecoder,
  PROTOCOL_VERSION,
  TerminalClient,
  WireError,
  decodeClientMsg,
  encodeBrokerFrame,
  type BrokerMsg,
  type ByteStream,
  type ClientMsg,
  type PackedRow,
} from '../src/index.ts'
import { Input } from '../src/input.ts'
import type { Metrics, Painter, Scene } from '../src/painter.ts'
import { MAX_HELLO_FRAME_PAYLOAD } from '../src/wire/constants.ts'
import { installFrames } from './_frames.ts'
import { FakeSource } from './_source.ts'
import { frame, row } from './_support.ts'
import { mountedView, settled } from './_view.ts'

beforeEach(() => installFrames())

class CustomMetricsPainter implements Painter {
  readonly canvas = document.createElement('canvas')
  readonly metrics: Metrics
  readonly scenes: Scene[] = []
  constructor(metrics: Metrics) {
    this.metrics = metrics
  }
  resize(): void {}
  setFont(): void {}
  paint(scene: Scene): void {
    this.scenes.push(scene)
  }
  dispose(): void {}
}

describe('Audit-11 view pointer, input, paging, and wire parity', () => {
  it('HiDPI pointer reporting has zero drift and reaches rightmost/bottom cells at dpr=2 (8.5x16.5)', () => {
    const hiDpiPainter = new CustomMetricsPainter({ cellWidth: 8.5, cellHeight: 16.5, baseline: 13, pixelRatio: 2 })
    const { source, view, painted } = mountedView({ painter: () => hiDpiPainter })
    source.send(
      frame({
        size: { cols: 120, rows: 40 },
        rows: [row(0, 'top')],
        modes: {
          mouse: true,
          altScreen: false,
          reverseVideo: false,
          bracketedPaste: false,
        },
        fullSync: true,
      }),
    )
    painted()

    const widthCss = 120 * 8.5
    const heightCss = 40 * 16.5
    hiDpiPainter.canvas.getBoundingClientRect = () =>
      ({
        left: 0,
        top: 0,
        right: widthCss,
        bottom: heightCss,
        width: widthCss,
        height: heightCss,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect

    const sendClick = (col: number, rowIdx: number) => {
      const init = {
        button: 0,
        clientX: (col + 0.5) * 8.5,
        clientY: (rowIdx + 0.5) * 16.5,
        bubbles: true,
        cancelable: true,
      }
      const down = new MouseEvent('pointerdown', init)
      Object.defineProperty(down, 'pointerId', { value: 1 })
      view.element.dispatchEvent(down)
      const pressed = source.pointers.at(-1)!
      const up = new MouseEvent('pointerup', init)
      Object.defineProperty(up, 'pointerId', { value: 1 })
      view.element.dispatchEvent(up)
      return pressed
    }

    const p115 = sendClick(115, 38)
    expect(p115.cellPx).toEqual({ width: 17, height: 33 })
    expect(Math.floor(p115.xPx / p115.cellPx.width)).toBe(115)
    expect(Math.floor(p115.yPx / p115.cellPx.height)).toBe(38)

    const pEdge = sendClick(119, 39)
    expect(Math.floor(pEdge.xPx / pEdge.cellPx.width)).toBe(119)
    expect(Math.floor(pEdge.yPx / pEdge.cellPx.height)).toBe(39)
  })

  it('Input preserves multi-codepoint printable keys (Arabic, Indic, emoji) while excluding W3C named keys & controls', () => {
    const source = new FakeSource()
    const input = new Input(source, {
      mac: false,
      paste: () => {},
      copy: () => {},
      focused: () => {},
    })
    document.body.appendChild(input.field)
    try {
      const press = (key: string, code: string) => {
        input.field.dispatchEvent(new KeyboardEvent('keydown', { key, code, bubbles: true, cancelable: true }))
        return source.keys.at(-1)!
      }

      expect(press('لا', 'KeyB').text).toBe('لا')
      expect(press('ज्ञ', 'Digit5').text).toBe('ज्ञ')
      expect(press('❤️', 'Unidentified').text).toBe('❤️')
      expect(press('Enter', 'Enter').text).toBe('')
      expect(press('ArrowUp', 'ArrowUp').text).toBe('')
      expect(press('F12', 'F12').text).toBe('')
      expect(press('\x1b', 'Escape').text).toBe('')
      expect(press('a\x1b', 'KeyA').text).toBe('')
    } finally {
      input.dispose()
      input.field.remove()
    }
  })

  it('askPage reschedules when new doubted rows appear in an in-flight page whose fetch returned empty', async () => {
    const { source, view, painted } = mountedView()
    let resolveFirstFetch!: (rows: readonly PackedRow[]) => void
    let fetchCalls = 0
    source.fetchRows = async (_epoch, fromLine, count) => {
      fetchCalls += 1
      if (fetchCalls === 1) {
        return await new Promise<readonly PackedRow[]>((resolve) => {
          resolveFirstFetch = resolve
        })
      }
      const out: PackedRow[] = []
      for (let l = fromLine; l < fromLine + count; l += 1) {
        out.push(row(l, `fresh-${l}`))
      }
      return out
    }

    // Active screen at 200..209; lines 180..199 in page 0 are missing history.
    source.send(
      frame({
        epoch: 1,
        size: { cols: 20, rows: 10 },
        firstActiveLine: 200,
        scrollbackLines: 200,
        rows: Array.from({ length: 10 }, (_, i) => row(200 + i, `orig-${200 + i}`)),
        fullSync: true,
      }),
    )
    painted()

    // Scroll up into page 0 (lines 195..204) -> triggers first fetchRows for page 0.
    view.scrollBy(-5)
    painted()
    expect(fetchCalls).toBe(1)

    // While page 0 fetch is in flight, scrollDelta advances firstActive to 205, marking 200..204 doubted in page 0.
    source.send(
      frame({
        epoch: 1,
        size: { cols: 20, rows: 10 },
        firstActiveLine: 205,
        scrollbackLines: 205,
        scrollDelta: 5,
        rows: Array.from({ length: 5 }, (_, i) => row(210 + i, `live-${210 + i}`)),
        fullSync: false,
      }),
    )
    painted()
    expect(fetchCalls).toBe(1)

    // Original fetch returns [] (blank lines 180..199). Renderer must notice doubted rows 200..204 and reschedule!
    resolveFirstFetch([])
    await settled()
    painted()
    expect(fetchCalls).toBe(2)
    await settled()
    const scene = painted()
    const texts = scene.rows.map((r) => r?.glyphs.map((g) => g.text).join('') ?? '')
    expect(texts).toContain('fresh-200')
  })

  it('FrameDecoder enforces pre-auth MAX_HELLO_FRAME_PAYLOAD and fetchRows validates epoch & row count bounds', async () => {
    // 1. Pre-auth oversized frame (> MAX_HELLO_FRAME_PAYLOAD) is rejected by TerminalClient.connect(),
    //    and non-finite `NaN` limits fail closed rather than disabling the `MAX_FRAME_PAYLOAD` cap.
    const nanDec = new FrameDecoder(Number.NaN)
    const tinyFrame = encodeBrokerFrame(CONTROL_STREAM_ID, 1, {
      kind: 'error',
      code: 'unauthorized',
      message: 'x',
    })
    expect(() => nanDec.push(tinyFrame)).toThrow(WireError)
    const dec2 = new FrameDecoder()
    dec2.setMaxPayloadLen(Number.NaN)
    expect(() => dec2.push(tinyFrame)).toThrow(WireError)

    const listeners = new Set<(chunk: Uint8Array) => void>()
    const closeListeners = new Set<() => void>()
    const stream: ByteStream = {
      write: () => {
        const huge = new Uint8Array(4 + 10 + MAX_HELLO_FRAME_PAYLOAD + 1)
        const dv = new DataView(huge.buffer)
        dv.setUint32(0, 10 + MAX_HELLO_FRAME_PAYLOAD + 1, true)
        for (const fn of listeners) fn(huge)
      },
      close: () => {
        for (const fn of closeListeners) fn()
      },
      onData: (fn) => {
        listeners.add(fn)
        return () => listeners.delete(fn)
      },
      onClose: (fn) => {
        closeListeners.add(fn)
        return () => closeListeners.delete(fn)
      },
    }
    await expect(TerminalClient.connect(stream, { clientName: 'test' })).rejects.toThrow(WireError)

    // 2. fetchRows rejects mismatched reply.epoch and non-monotonic/overflow duplicate rows.
    const dec = new FrameDecoder()
    const d2 = new Set<(chunk: Uint8Array) => void>()
    const c2 = new Set<() => void>()
    let nextRowsReply: BrokerMsg = { kind: 'rows', epoch: 99, rows: [row(0, 'wrong-epoch')], truncated: false }
    const sendBroker = (streamId: number, reqId: number, msg: BrokerMsg) => {
      const bytes = encodeBrokerFrame(streamId, reqId, msg)
      queueMicrotask(() => {
        for (const fn of d2) fn(bytes)
      })
    }
    const stream2: ByteStream = {
      write: (bytes) => {
        for (const f of dec.push(bytes)) {
          if (f.kind !== 'frame') continue
          const msg: ClientMsg = decodeClientMsg(f.header.msgType, f.payload)
          if (msg.kind === 'hello') {
            sendBroker(CONTROL_STREAM_ID, f.header.reqId, {
              kind: 'helloOk',
              protocolVersion: PROTOCOL_VERSION,
              authRequired: false,
              serverNonce: new Uint8Array(32),
              capabilities: 0,
              wordDelimiters: ' ',
            })
          } else if (msg.kind === 'attach') {
            sendBroker(f.header.streamId, f.header.reqId, {
              kind: 'attached',
              session: msg.session,
              streamId: msg.streamId,
              size: { cols: 80, rows: 24 },
              epoch: 1,
              firstActiveLine: 0,
              scrollbackLines: 0,
              foreground: null,
              statuses: [],
            })
          } else if (msg.kind === 'fetchRows') {
            sendBroker(f.header.streamId, f.header.reqId, nextRowsReply)
          }
        }
      },
      close: () => {
        for (const fn of c2) fn()
      },
      onData: (fn) => {
        d2.add(fn)
        return () => d2.delete(fn)
      },
      onClose: (fn) => {
        c2.add(fn)
        return () => c2.delete(fn)
      },
    }

    const client = await TerminalClient.connect(stream2, { clientName: 'test' })
    const session = await client.attachSession(1)
    await expect(session.fetchRows(1, 0, 5)).rejects.toThrow(/epoch/)

    nextRowsReply = {
      kind: 'rows',
      epoch: 1,
      rows: [row(0, 'dup1'), row(0, 'dup2')],
      truncated: true,
    }
    await expect(session.fetchRows(1, 0, 5)).rejects.toThrow(/out of range/)

    client.close()
  })
})
