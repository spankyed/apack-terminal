// Lifecycle edges of a TerminalView: a dispose re-entered from a callback, a subscribe that throws, and
// input after dispose.
import { beforeEach, describe, expect, it } from 'vitest'
import { installFrames } from './_frames.ts'
import { FakeSource } from './_source.ts'
import { frame, row } from './_support.ts'
import { RecordingPainter, mountedView } from './_view.ts'

beforeEach(() => installFrames())

class CountingPainter extends RecordingPainter {
  disposed = 0
  override dispose(): void { this.disposed += 1 }
}

describe('TerminalView lifecycle edges', () => {
  it('disposes once when a callback fired during dispose calls dispose again, and fires no events meanwhile', () => {
    const source = new FakeSource()
    const painter = new CountingPainter()
    let view!: ReturnType<typeof mountedView>['view']
    const ended: Array<string | undefined> = []
    // A synchronous broker answers the FrameAck sent while pausing with the session's exit.
    source.ackFrame = (seq) => {
      source.acknowledged.push(seq)
      source.pushEvent({ kind: 'exited', exitCode: 0, signal: null })
    }
    ;({ view } = mountedView({
      painter: () => painter,
      onEnded: (reason) => {
        ended.push(reason)
        view.dispose()
      },
    }, source))
    source.send(frame({ seq: 1, rows: [row(0, 'x')] }))

    view.dispose()

    expect(painter.disposed).toBe(1)
    expect(ended).toEqual([])
    expect(source.acknowledged).toEqual([1])
  })

  it('disposes once when the source re-enters dispose from a call dispose makes', () => {
    const source = new FakeSource()
    const painter = new CountingPainter()
    const { view } = mountedView({ painter: () => painter }, source)
    source.send(frame({ seq: 1, rows: [row(0, 'x')] }))
    view.setFocused(true)
    source.sendFocus = (focused) => {
      source.focus_.push(focused)
      view.dispose()
    }

    view.dispose()

    expect(painter.disposed).toBe(1)
    expect(source.focus_.at(-1)).toBe(false)
  })

  it('does not dispose twice when onEnded disposes during an unmount', () => {
    const source = new FakeSource()
    const painter = new CountingPainter()
    let view!: ReturnType<typeof mountedView>['view']
    source.ackFrame = (seq) => {
      source.acknowledged.push(seq)
      source.pushEvent({ kind: 'exited', exitCode: 0, signal: null })
    }
    ;({ view } = mountedView({ painter: () => painter, onEnded: () => view.dispose() }, source))
    source.send(frame({ seq: 1, rows: [row(0, 'x')] }))

    view.unmount()
    view.dispose()

    expect(painter.disposed).toBe(1)
    expect(view.element.isConnected).toBe(false)
  })

  it('leaves a view unmounted, not listening, when subscribing throws, so the host can mount it again', () => {
    const source = new FakeSource()
    const subscribe = source.subscribe.bind(source)
    let fail = false
    source.subscribe = ((sink, options) => {
      if (fail) throw new Error('subscribe failed')
      return subscribe(sink, options)
    }) as typeof source.subscribe
    const { view, host } = mountedView({}, source)
    view.unmount()

    fail = true
    expect(() => view.mount(host)).toThrow('subscribe failed')
    expect(view.element.isConnected).toBe(false)

    fail = false
    view.mount(host)
    expect(source.subscribed).toBe(2)
    expect(source.sink).not.toBeNull()
    expect(view.element.parentElement).toBe(host)
    source.send(frame({ seq: 1, rows: [row(0, 'x')] }))
    expect(view.store.row(0)).toBeDefined()
  })

  it('sends no input after dispose', () => {
    const { view, source } = mountedView()
    view.dispose()
    view.typeText('rm -rf x\n')
    view.clear()
    expect(source.texts).toEqual([])
    expect(source.keys).toEqual([])
  })
})
