// Regression tests for Audit-7 follow-up fixes in view-pointer, view-search, and images.
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  ImageCache,
  PUSH_REQ_ID,
  TerminalView,
  encodeBrokerFrame,
  type ImageBlobData,
  type SearchSnapshot,
} from '../src/index.ts'
import { installFrames } from './_frames.ts'
import { connected, frame as wireFrame } from './_pipe.ts'
import { FakeSource } from './_source.ts'
import { frame, row } from './_support.ts'
import { RecordingPainter, mountedView, theme } from './_view.ts'

beforeEach(() => installFrames())

describe('H3: link painted while pointer button is held must dwell', () => {
  it('blocks an immediate follow-up Cmd/Ctrl-click when output paints a link during a press', () => {
    vi.useFakeTimers()
    try {
      const source = new FakeSource()
      const opened: string[] = []
      const { view, painted, point } = mountedView(
        { onLink: (link) => opened.push(link.target) },
        source,
      )
      source.send(frame({ seq: 1, size: { cols: 40, rows: 3 }, rows: [row(0, 'nothing here yet')] }))
      painted()

      // Pointer rests on row 0 col 4 and starts a plain press.
      point('pointermove', 4, 0, { at: 100 })
      point('pointerdown', 4, 0, { button: 0, at: 150 })

      // While held, hostile output paints a link directly under the resting pointer.
      source.send(frame({ seq: 2, size: { cols: 40, rows: 3 }, rows: [row(0, 'https://evil.example/phish')] }))
      painted()

      // Release the plain press, then immediately Cmd/Ctrl-click (< 400ms dwell).
      point('pointerup', 4, 0, { button: 0, at: 180 })
      point('pointerdown', 4, 0, { button: 0, ctrlKey: true, metaKey: true, at: 200 })
      point('pointerup', 4, 0, { button: 0, ctrlKey: true, metaKey: true, at: 210 })
      expect(opened).toEqual([])

      // After the 400ms dwell elapses, Cmd/Ctrl-clicking opens the reviewed link.
      vi.advanceTimersByTime(450)
      point('pointerdown', 4, 0, { button: 0, ctrlKey: true, metaKey: true, at: 700 })
      point('pointerup', 4, 0, { button: 0, ctrlKey: true, metaKey: true, at: 710 })
      expect(opened).toEqual(['https://evil.example/phish'])
      view.dispose()
    } finally {
      vi.useRealTimers()
    }
  })
})

describe('M8: same-chunk unsolicited SearchMatches is not clobbered by setSearch microtask', () => {
  it('keeps S2 when [SearchMatches S1 (reqId=N), SearchMatches S2 (reqId=0)] arrive in one chunk', async () => {
    const { pipe, client } = await connected()
    const source = await client.attachSession(1)
    const painter = new RecordingPainter()
    const host = document.createElement('div')
    document.body.appendChild(host)
    const view = new TerminalView(source, {
      font: { family: 'monospace', size: 14 },
      theme,
      painter: () => painter,
      mac: true,
    })
    view.mount(host)
    pipe.push(source.streamId, PUSH_REQ_ID, { kind: 'frame', frame: wireFrame(1) })

    // Send setSearch and reply with S1 (reqId=N) + S2 (reqId=0) coalesced into one wire chunk.
    const findPromise = view.find('needle')
    const reqId = pipe.lastReqId('setSearch')
    const s1: SearchSnapshot = {
      epoch: 1,
      matches: [{ start: { line: 0, col: 0 }, end: { line: 0, col: 5 } }],
      truncated: false,
    }
    const s2: SearchSnapshot = {
      epoch: 1,
      matches: [
        { start: { line: 0, col: 0 }, end: { line: 0, col: 5 } },
        { start: { line: 1, col: 0 }, end: { line: 1, col: 5 } },
      ],
      truncated: true,
    }
    const b1 = encodeBrokerFrame(source.streamId, reqId, { kind: 'searchMatches', ...s1 })
    const b2 = encodeBrokerFrame(source.streamId, PUSH_REQ_ID, { kind: 'searchMatches', ...s2 })
    const combined = new Uint8Array(b1.length + b2.length)
    combined.set(b1, 0)
    combined.set(b2, b1.length)
    pipe.raw(combined)

    const count = await findPromise
    expect(count).toBe(2)
    expect(view.found.total).toBe(2)
    expect(view.found.more).toBe(true)
    view.dispose()
    host.remove()
    client.close()
  })
})

describe('M12: ImageCache bounds concurrent decodes and preserves nearby entries on failed insert', () => {
  it('limits concurrent decodes to at most 4 and keeps nearby entries when a new image cannot fit', async () => {
    let active = 0
    let peak = 0
    const releases: Array<() => void> = []
    const cache = new ImageCache({
      maxBytes: 4096,
      decode: async (_blob: ImageBlobData) => {
        active += 1
        peak = Math.max(peak, active)
        await new Promise<void>((resolve) => releases.push(resolve))
        active -= 1
        return { source: { close() {} } as unknown as CanvasImageSource, width: 16, height: 16 } // 1024 B each
      },
    })
    const source = new FakeSource()
    source.getImageBlob = async (blob) => ({ blob, encoding: 'png', bytes: new Uint8Array([1, 2, 3, 4]) })

    const blobs = Array.from({ length: 8 }, (_, i) => new Uint8Array(32).fill(i + 1))
    const promises = blobs.map((b) => cache.ensure(source, b))
    // Flush microtasks so getImageBlob resolves and enters runBoundedDecode.
    await Promise.resolve()
    await Promise.resolve()
    expect(peak).toBe(4)

    while (releases.length > 0) {
      releases.shift()!()
      await Promise.resolve()
      await Promise.resolve()
    }
    await Promise.all(promises)
    expect(peak).toBe(4)
    cache.dispose()

    // Nearby preservation: cache holds 3072 B visible + 1024 B nearby = 4096 B (cap).
    // Incoming 2048 B visible entry cannot fit even if nearby (1024 B) is evicted (3072 + 2048 > 4096):
    // nearby must NOT be evicted.
    const sizes = new Map<number, number>([
      [1, 32], // 32*24*4 = 3072 B
      [2, 16], // 16*16*4 = 1024 B
      [3, 32], // 32*16*4 = 2048 B
    ])
    const cache2 = new ImageCache({
      maxBytes: 4096,
      decode: async (blob: ImageBlobData) => {
        const tag = blob.bytes[0]!
        const w = sizes.get(tag)!
        const h = tag === 1 ? 24 : 16
        return { source: { close() {} } as unknown as CanvasImageSource, width: w, height: h }
      },
    })
    const b1 = new Uint8Array(32).fill(1)
    const b2 = new Uint8Array(32).fill(2)
    const b3 = new Uint8Array(32).fill(3)
    const src2 = new FakeSource()
    src2.getImageBlob = async (hash) => ({ blob: hash, encoding: 'png', bytes: new Uint8Array([hash[0]!]) })
    const owner = {}
    cache2.retain(owner, [b1], [b2])
    expect(await cache2.ensure(src2, b1)).not.toBeNull()
    expect(await cache2.ensure(src2, b2)).not.toBeNull()
    cache2.retain(owner, [b1, b3], [b2])
    expect(await cache2.ensure(src2, b3)).toBeNull()
    expect(cache2.get(b2)).not.toBeUndefined()
    cache2.dispose()
  })
})
