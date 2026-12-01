// What a `TerminalClient` holds to when its transport delivers bytes synchronously, re-entrantly, or a
// callback throws: wire order, returned credit, and a close that always completes.
import { describe, expect, it } from 'vitest'
import {
  CONTROL_STREAM_ID,
  DisconnectedError,
  FIN_FRAME,
  FrameDecoder,
  PROTOCOL_VERSION,
  PUSH_REQ_ID,
  TerminalClient,
  decodeClientMsg,
  encodeBrokerFrame,
  packRow,
  type BrokerMsg,
  type ByteStream,
  type ClientMsg,
  type FrameUpdate,
  type SessionEvent,
} from '../src/index.ts'

/** A broker on the far side of a synchronous transport: every write is answered before it returns. */
class SyncPipe {
  readonly sent: Array<{ readonly streamId: number; readonly reqId: number; readonly msg: ClientMsg }> = []
  closed = false
  hook?: (streamId: number, reqId: number, msg: ClientMsg) => void
  unsubDataThrows = false
  private readonly decoder = new FrameDecoder()
  private readonly dataHandlers = new Set<(chunk: Uint8Array) => void>()
  private readonly closeHandlers = new Set<() => void>()

  readonly stream: ByteStream = {
    write: (bytes) => {
      if (this.closed) return
      for (const f of this.decoder.push(bytes)) {
        if (f.kind === 'fin') continue
        const msg = decodeClientMsg(f.header.msgType, f.payload)
        this.sent.push({ streamId: f.header.streamId, reqId: f.header.reqId, msg })
        if (msg.kind === 'hello') {
          this.push(CONTROL_STREAM_ID, f.header.reqId, {
            kind: 'helloOk', protocolVersion: PROTOCOL_VERSION, serverNonce: new Uint8Array(32),
            authRequired: false, capabilities: 0, wordDelimiters: ' ',
          })
        } else if (msg.kind === 'attach') {
          this.push(CONTROL_STREAM_ID, f.header.reqId, {
            kind: 'attached', session: msg.session, streamId: msg.streamId, size: { cols: 80, rows: 24 },
            epoch: 1, firstActiveLine: 0, scrollbackLines: 0, foreground: null, statuses: [],
          })
        }
        this.hook?.(f.header.streamId, f.header.reqId, msg)
      }
    },
    onData: (cb) => {
      this.dataHandlers.add(cb)
      return () => {
        if (this.unsubDataThrows) throw new Error('unsubscribe failed')
        this.dataHandlers.delete(cb)
      }
    },
    onClose: (cb) => {
      this.closeHandlers.add(cb)
      return () => this.closeHandlers.delete(cb)
    },
    close: () => {
      if (this.closed) return
      this.closed = true
      for (const cb of [...this.closeHandlers]) cb()
    },
  }

  push(streamId: number, reqId: number, msg: BrokerMsg): void {
    this.raw(encodeBrokerFrame(streamId, reqId, msg))
  }

  raw(bytes: Uint8Array): void {
    for (const cb of [...this.dataHandlers]) cb(bytes)
  }

  acks(streamId?: number): number[] {
    return this.sent
      .filter((s) => s.msg.kind === 'frameAck' && (streamId === undefined || s.streamId === streamId))
      .map((s) => (s.msg as Extract<ClientMsg, { kind: 'frameAck' }>).seq)
  }
}

function frame(seq: number): FrameUpdate {
  return {
    seq, epoch: 1, size: { cols: 80, rows: 24 }, firstActiveLine: 0, scrollbackLines: 0, scrollDelta: 0,
    cursor: { col: 0, row: 0, shape: 'block', blinking: false, hidden: false },
    modes: { altScreen: false, mouse: false, reverseVideo: false, bracketedPaste: false },
    palette: null, rows: [packRow({ line: 0, runs: [{ colStart: 0, colLen: 1, text: 'x' }] })], imagesGen: 0,
    fullSync: seq === 1,
  }
}

const frameBytes = (streamId: number, seq: number) => encodeBrokerFrame(streamId, PUSH_REQ_ID, { kind: 'frame', frame: frame(seq) })

function cat(...parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0))
  let at = 0
  for (const p of parts) {
    out.set(p, at)
    at += p.length
  }
  return out
}

const noSearch = { onSearchMatches: () => {}, onSearchDelta: () => {} }

describe('TerminalClient dispatch on a synchronous transport', () => {
  it('delivers every frame of a broker that answers each FrameAck with the next frame, without recursing', async () => {
    const pipe = new SyncPipe()
    const errors: unknown[] = []
    const client = await TerminalClient.connect(pipe.stream, { onCallbackError: (e) => errors.push(e) })
    const source = await client.attachSession(1)
    const other = await client.attachSession(2)
    const N = 20_000
    let next = 2
    pipe.hook = (streamId, _reqId, msg) => {
      if (msg.kind === 'frameAck' && streamId === source.streamId && next <= N) pipe.push(streamId, PUSH_REQ_ID, { kind: 'frame', frame: frame(next++) })
    }
    const seen: number[] = []
    const events: SessionEvent[] = []
    source.subscribe({ ...noSearch, onFrame: (f) => seen.push(f.seq), onEvent: (e) => events.push(e) })
    other.subscribe({ ...noSearch, onFrame: () => {} })

    pipe.push(source.streamId, PUSH_REQ_ID, { kind: 'frame', frame: frame(1) })

    expect(seen.length).toBe(N)
    expect(seen.every((seq, i) => seq === i + 1)).toBe(true)
    expect(client.isClosed).toBe(false)
    expect(events).toEqual([])
    expect(errors).toEqual([])
    expect(pipe.acks(source.streamId).at(-1)).toBe(N)
    // The connection still answers.
    const listing = client.listSessions()
    pipe.push(CONTROL_STREAM_ID, pipe.sent.at(-1)!.reqId, { kind: 'sessionsList', sessions: [] })
    await expect(listing).resolves.toEqual([])
  })

  it('delivers a chunk that arrives during a callback after the rest of the chunk being dispatched', async () => {
    const pipe = new SyncPipe()
    const client = await TerminalClient.connect(pipe.stream)
    const source = await client.attachSession(1)
    const seen: number[] = []
    source.subscribe({
      ...noSearch,
      onFrame: (f) => {
        seen.push(f.seq)
        if (f.seq === 1) pipe.raw(frameBytes(source.streamId, 3))
      },
    })
    pipe.raw(cat(frameBytes(source.streamId, 1), frameBytes(source.streamId, 2)))

    expect(seen).toEqual([1, 2, 3])
    const acks = pipe.acks(source.streamId)
    expect(acks.at(-1)).toBe(3)
    for (let i = 1; i < acks.length; i += 1) expect(acks[i]!).toBeGreaterThanOrEqual(acks[i - 1]!)
  })

  it('keeps wire order for frames, events and close that arrive re-entrantly in separate chunks', async () => {
    const pipe = new SyncPipe()
    const client = await TerminalClient.connect(pipe.stream)
    const source = await client.attachSession(1)
    const log: string[] = []
    source.subscribe({
      ...noSearch,
      onFrame: (f) => {
        log.push(`frame:${f.seq}`)
        if (f.seq === 1) {
          pipe.push(source.streamId, PUSH_REQ_ID, { kind: 'title', title: 't' })
          pipe.raw(frameBytes(source.streamId, 3))
        }
      },
      onEvent: (e) => log.push(`event:${e.kind}`),
    })
    pipe.raw(cat(frameBytes(source.streamId, 1), frameBytes(source.streamId, 2)))
    pipe.raw(FIN_FRAME)

    expect(log).toEqual(['frame:1', 'frame:2', 'event:title', 'frame:3', 'event:streamClosed'])
    expect(client.isClosed).toBe(true)
  })

  it('completes a close even when unsubscribing from the transport throws', async () => {
    const pipe = new SyncPipe()
    const errors: unknown[] = []
    const client = await TerminalClient.connect(pipe.stream, { onCallbackError: (e) => errors.push(e) })
    const source = await client.attachSession(1)
    const events: string[] = []
    source.subscribe({ ...noSearch, onFrame: () => {}, onEvent: (e) => events.push(e.kind) })
    const listing = client.listSessions()
    pipe.unsubDataThrows = true

    pipe.raw(FIN_FRAME)

    expect(client.isClosed).toBe(true)
    await expect(listing).rejects.toBeInstanceOf(DisconnectedError)
    expect(events).toEqual(['streamClosed'])
    expect(errors.length).toBe(1)
  })
})
