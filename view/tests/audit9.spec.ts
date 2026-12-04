import { describe, expect, it } from 'vitest'
import { ImageCache, linkAt, linkRuns, localTextOf, RowStore, urls, type ImageBlobData, type PackedRow } from '../src/index.ts'
import { CommandFoldController } from '../src/view-commands.ts'
import { Viewport } from '../src/viewport.ts'
import { FakeSource } from './_source.ts'
import { frame, row } from './_support.ts'

function packedRow(line: number, text: string, wrapped = false, linkTarget?: string): PackedRow {
  return linkTarget ? row(line, text, { wrapped, links: ['', linkTarget], linkIdx: 1 }) : row(line, text, { wrapped })
}

describe('Audit-9 B4/H6/L6 view hardening', () => {
  it('B4: pads omitted trailing cells on wrapped rows in linkAt, linkRuns, and localTextOf', () => {
    // Row 0 (80 cols) ends at col 16 with `https://good.com`, followed by 64 omitted blank/placeholder
    // cells and RowFlag.WRAPPED; Row 1 starts at col 0 with `.evil.com`.
    const r0 = packedRow(0, 'https://good.com', true)
    const r1 = packedRow(1, '.evil.com', false)
    const map = new Map<number, PackedRow>([
      [0, r0],
      [1, r1],
    ])
    const link = linkAt(r0, 4, [urls], (l) => map.get(l), 80)
    expect(link?.target).toBe('https://good.com')

    // Full-width wrapped URL (fills all 16 cols of a 16-col terminal) STILL joins seamlessly!
    const fullLink = linkAt(r0, 4, [urls], (l) => map.get(l), 16)
    expect(fullLink?.target).toBe('https://good.com.evil.com')

    // OSC 8 declared link with omitted trailing gap on an 80-col wrapped row must NOT span into row 1.
    const d0 = packedRow(0, 'click', true, 'https://example.com')
    const d1 = packedRow(1, 'next', false, 'https://example.com')
    const dMap = new Map<number, PackedRow>([
      [0, d0],
      [1, d1],
    ])
    const dLink = linkAt(d0, 1, [urls], (l) => dMap.get(l), 80)!
    expect(linkRuns(dLink, d0, 1, (l) => dMap.get(l), 80)).toEqual([{ line: 0, from: 0, to: 5 }])
    expect(linkRuns(dLink, d0, 1, (l) => dMap.get(l), 5)).toEqual([
      { line: 0, from: 0, to: 5 },
      { line: 1, from: 0, to: 4 },
    ])

    // localTextOf preserves trailing spaces up to store.columns on wrapped rows.
    const store = new RowStore()
    store.apply(frame({ size: { cols: 20, rows: 2 }, rows: [r0, r1], fullSync: true }))
    expect(localTextOf(store, { start: { line: 0, col: 0 }, end: { line: 1, col: 8 } })).toBe(
      'https://good.com    .evil.com',
    )

    // Review #4: 1-column `SPACER_HEAD` before a wrapped 2-cell wide char (`中`) at col `columns - 1`
    // must NOT insert a spurious space in linkAt, linkRuns, or localTextOf!
    const w0 = packedRow(0, 'https://a', true) // 9 cols on a 10-col terminal -> 1-col SPACER_HEAD
    const w1 = packedRow(1, '中b', false) // col 0 is width-2 `中`
    const wMap = new Map<number, PackedRow>([
      [0, w0],
      [1, w1],
    ])
    expect(linkAt(w0, 4, [urls], (l) => wMap.get(l), 10)?.target).toBe('https://a中b')
    const dw0 = packedRow(0, 'https://a', true, 'https://example.org')
    const dw1 = packedRow(1, '中b', false, 'https://example.org')
    const dwMap = new Map<number, PackedRow>([
      [0, dw0],
      [1, dw1],
    ])
    const dwLink = linkAt(dw0, 1, [urls], (l) => dwMap.get(l), 10)!
    expect(linkRuns(dwLink, dw0, 1, (l) => dwMap.get(l), 10)).toEqual([
      { line: 0, from: 0, to: 9 },
      { line: 1, from: 0, to: 3 },
    ])
    const wStore = new RowStore()
    wStore.apply(frame({ size: { cols: 10, rows: 2 }, rows: [w0, w1], fullSync: true }))
    expect(localTextOf(wStore, { start: { line: 0, col: 0 }, end: { line: 1, col: 2 } })).toBe('https://a中b')
  })

  it('H6: ImageCache bounds concurrent getImageBlob RPCs, caps queue depth, and prioritizes visible over nearby', async () => {
    let activeFetches = 0
    let peakFetches = 0
    const fetchOrder: number[] = []
    const fetchReleases: Array<() => void> = []

    const cache = new ImageCache({
      maxBytes: 1024 * 1024,
      decode: async (_blob: ImageBlobData) => ({
        source: { close() {} } as unknown as CanvasImageSource,
        width: 4,
        height: 4,
      }),
    })
    const source = new FakeSource()
    source.getImageBlob = async (blob: Uint8Array) => {
      activeFetches += 1
      peakFetches = Math.max(peakFetches, activeFetches)
      fetchOrder.push(blob[0]!)
      await new Promise<void>((resolve) => fetchReleases.push(resolve))
      activeFetches -= 1
      return { blob, encoding: 'png', bytes: new Uint8Array([1, 2, 3, 4]) }
    }

    // Flood 200 distinct blobs: concurrent getImageBlob calls must stay <= 8 and excess beyond
    // queue cap return null immediately without flooding the transport.
    const blobs = Array.from({ length: 200 }, (_, i) => {
      const b = new Uint8Array(32)
      b[0] = i & 0xff
      b[1] = (i >> 8) & 0xff
      return b
    })
    // Mark blob 12 as visible and blobs 8..11 as nearby so blob 12 jumps ahead of nearby once a slot frees.
    cache.retain({}, [blobs[12]!], [blobs[8]!, blobs[9]!, blobs[10]!, blobs[11]!])
    const promises = blobs.map((b) => cache.ensure(source, b))
    await Promise.resolve()
    expect(peakFetches).toBeLessThanOrEqual(8)
    expect(fetchReleases.length).toBe(8)

    // Release one active slot: visible blob 12 must be picked before nearby blobs 8..11!
    fetchReleases.shift()!()
    await new Promise((r) => setTimeout(r, 0))
    expect(fetchOrder[8]).toBe(12)

    // Drain remaining active/queued fetches.
    for (let guard = 0; guard < 500 && fetchReleases.length > 0; guard += 1) {
      fetchReleases.shift()!()
      await new Promise((r) => setTimeout(r, 0))
    }
    await Promise.all(promises)
    expect(peakFetches).toBe(8)
    // Excess blobs past active(8)+queue(64)=72 were shed without calling getImageBlob.
    expect(fetchOrder.length).toBe(72)

    // Review #5: shared cache — View A queues 72 visible images; View B asks for 1 visible image
    // with `viewBPaint`. Once View A's fetches finish (even if all fail), `viewBPaint` MUST fire!
    const failReleases: Array<() => void> = []
    const sharedSrc = new FakeSource()
    sharedSrc.getImageBlob = async () => {
      await new Promise<void>((resolve) => failReleases.push(resolve))
      throw new Error('simulated fetch failure')
    }
    const viewA = {}
    const viewB = {}
    const aBlobs = Array.from({ length: 72 }, (_, i) => {
      const b = new Uint8Array(32)
      b[0] = i + 1
      b[2] = 0xaa
      return b
    })
    const bBlob = new Uint8Array(32).fill(0xbb)
    cache.retain(viewA, aBlobs, [])
    cache.retain(viewB, [bBlob], [])
    const aPromises = aBlobs.map((b) => cache.ensure(sharedSrc, b))
    let viewBRepaints = 0
    const bResult = await cache.ensure(sharedSrc, bBlob, () => {
      viewBRepaints += 1
    })
    expect(bResult).toBeNull()
    for (let guard = 0; guard < 500 && failReleases.length > 0; guard += 1) {
      failReleases.shift()!()
      await new Promise((r) => setTimeout(r, 0))
    }
    await Promise.all(aPromises)
    expect(viewBRepaints).toBe(1)
    cache.dispose()
  })

  it('L6: CommandFoldController filters non-finite/fractional/negative folds and binary-searches foldStartingAt', () => {
    const store = new RowStore()
    const viewport = new Viewport(store)
    const ctrl = new CommandFoldController(viewport, 0)

    // Non-finite (`Infinity`, `NaN`), negative, and fractional folds must be filtered cleanly
    // so `layout()` can never hang in an infinite loop.
    ctrl.setFolds([
      { first: 0, last: Number.POSITIVE_INFINITY },
      { first: Number.NaN, last: 5 },
      { first: -2, last: 3 },
      { first: 1.5, last: 4.5 },
      { first: 10, last: 20 },
      { first: 30, last: 40 },
      { first: 50, last: 60 },
    ])

    expect(ctrl.foldStartingAt(0)).toBeUndefined()
    expect(ctrl.foldStartingAt(10)).toEqual({ first: 10, last: 20 })
    expect(ctrl.foldStartingAt(30)).toEqual({ first: 30, last: 40 })
    expect(ctrl.foldStartingAt(50)).toEqual({ first: 50, last: 60 })
    expect(ctrl.foldStartingAt(25)).toBeUndefined()
    expect(ctrl.layout().lines.length).toBeLessThanOrEqual(100)
  })
})
