import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setImmediate as settle } from 'node:timers/promises'
import test from 'node:test'
import { start } from './dvm-bridge.mjs'

class Pipe extends EventEmitter {
  writable = true
  lines = []
  get types() { return this.lines.map(line => line.type) }
  send(bytes) { this.emit('data', Buffer.from(bytes)) }
  write(line) { this.lines.push(JSON.parse(line)); return true }
  unref() {}
  setTimeout() {}
  destroySoon() { this.destroy() }
  destroy() {
    if (!this.writable) return
    this.writable = false
    this.emit('close')
  }
}

function agent(id, status = 'idle') {
  return {
    id, session: { id }, status, inbox: { nextTurn: [], nextStep: [] },
    held: false,
    runMaintenance(task) {
      if (this.held || this.status !== 'idle') throw Error('occupied')
      this.held = true
      this.abort = new AbortController()
      return task(this.abort.signal).finally(() => { this.held = false })
    }
  }
}

function host(t, ...agents) {
  const home = realpathSync.native(mkdtempSync(join(tmpdir(), 'dvm-bridge-')))
  const dir = join(home, 'profiles', 'desktop')
  mkdirSync(dir, { recursive: true })
  const pid = process.pid
  const id = 'a'.repeat(32)
  const events = new EventEmitter()
  const jobs = new Map()
  const flushed = []
  let unload
  const ctx = {
    profileContext: { name: 'desktop', dir, home },
    agents: { list: () => agents.slice() },
    sessions: {
      list: () => agents.map(a => a.session),
      flush: async s => { flushed.push(s.id); return true },
    },
    sessionPersistence: { flush: async () => {} },
    jobs: {
      list: owner => jobs.get(owner) ?? [],
      events: { subscribe: (_, fn) => ctx.on('jobs', fn) },
    },
    on(name, fn) {
      events.on(name, fn)
      return () => events.off(name, fn)
    },
    effect(fn) { unload = fn() },
  }
  const pipe = new Pipe()
  const clock = t.mock.timers
  clock.enable({ apis: ['setInterval'] })
  start(ctx, path => {
    assert.equal(path, `\\\\.\\pipe\\dvm-bridge-v1-${pid}`)
    return pipe
  })
  t.after(() => {
    unload()
    rmSync(home, { recursive: true })
    assert.deepEqual(events.eventNames(), [])
  })
  clock.tick(500)
  assert.equal(pipe.listenerCount('data'), 0)
  writeFileSync(join(home, `.dvm-bridge-${pid}.ticket`), id)
  clock.tick(500)
  assert.deepEqual(events.eventNames(), [])
  function wait(extra) {
    const row = { v: 1, type: 'WAIT', mode: 'wait', home, profile: dir, pid, id, ...extra }
    const bytes = Buffer.from(JSON.stringify(row) + '\n')
    pipe.send(bytes.subarray(0, 10))
    assert.deepEqual(pipe.lines, [])
    pipe.send(bytes.subarray(10))
  }
  return { pipe, events, jobs, flushed, ctx, wait, unload, agents, clock }
}

test('rejects a stale ticket without disclosing paths', t => {
  const h = host(t, agent('a'))
  h.wait({ id: 'b'.repeat(32) })
  assert.equal(h.pipe.writable, false)
  assert.deepEqual(h.pipe.lines, [])
})

for (const bad of [{ pid: 0 }, { v: 0 }, { profile: 'other' }, { home: 'other' }, { mode: 'kill' }]) {
  test(`rejects ${JSON.stringify(bad)} before HELLO`, t => {
    const h = host(t, agent('a'))
    h.wait(bad)
    assert.deepEqual(h.pipe.types, ['ERROR'])
    assert.equal(h.pipe.lines[0].home, undefined)
    assert.equal(h.agents[0].held, false)
  })
}

test('oversized framing fails closed', t => {
  const h = host(t)
  h.pipe.send(' '.repeat(16 * 1024 + 2))
  assert.equal(h.pipe.writable, false)
  assert.deepEqual(h.pipe.lines, [])
})

test('safe skips a claimed batch and dependent agents, holds one pre-step, resumes on disconnect', async t => {
  const parent = agent('parent', 'running')
  const child = agent('child', 'running')
  const h = host(t, parent, child)
  h.wait({ mode: 'safe' })
  const [before] = h.events.listeners('agent/pre-step')
  const step = { agent: child, signal: new AbortController().signal, messages: [] }
  let continued = 0
  const next = async () => ++continued
  await before(step, next)
  parent.status = 'idle'
  h.events.emit('agent/status', { agent: parent, status: 'idle' })
  await before({ ...step, messages: [{}] }, next)
  assert.deepEqual(h.pipe.types, ['HELLO'])
  const paused = before(step, next)
  await settle()
  assert.equal(continued, 2)
  assert.equal(parent.held, true)
  assert.deepEqual(h.flushed, ['parent', 'child'])
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY'])
  h.pipe.destroy()
  assert.equal(await paused, 3)
  assert.equal(parent.held, false)
  assert.deepEqual(h.events.eventNames(), [])
})

test('wait claims true idle, revokes on inbox, rechecks jobs and new agents, unload releases all', async t => {
  const a = agent('a', 'running')
  const h = host(t, a)
  h.wait()
  assert.equal(h.events.listenerCount('agent/pre-step'), 0)
  a.status = 'idle'
  h.events.emit('agent/status', { agent: a, status: 'idle' })
  assert.equal(a.held, true)
  await settle()
  a.inbox.nextTurn.push({})
  h.events.emit('agent/inbox/inserted', { agent: a })
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY', 'REVOKE'])
  await settle()
  assert.equal(a.held, false)
  h.clock.tick(100)
  a.inbox.nextStep.push(a.inbox.nextTurn.pop())
  h.clock.tick(100)
  a.inbox.nextStep.pop()
  h.jobs.set(undefined, [{ status: 'running' }])
  h.clock.tick(100)
  h.jobs.delete(undefined)
  h.jobs.set('a', [{ status: 'stopping' }])
  h.clock.tick(100)
  h.jobs.clear()
  const b = agent('b', 'running')
  h.agents.push(b)
  h.events.emit('agent/created', { agent: b })
  h.clock.tick(100)
  assert.equal(a.held, false)
  b.status = 'idle'
  h.events.emit('agent/status', { agent: b, status: 'idle' })
  await settle()
  assert.equal(b.held, true)
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY', 'REVOKE', 'READY'])
  h.events.emit('jobs')
  assert.equal(h.pipe.types.at(-1), 'REVOKE')
  await settle()
  h.clock.tick(100)
  await settle()
  h.unload()
  await settle()
  assert.equal(a.held || b.held, false)
  assert.equal(h.pipe.writable, false)
})

test('session changes during flush invalidate a pending READY, even when a later attempt succeeds', async t => {
  const h = host(t, agent('a'))
  const slow = Promise.withResolvers()
  h.ctx.sessions.flush = () => slow.promise
  h.wait()
  h.events.emit('session/event')
  await settle()
  h.ctx.sessions.flush = async () => true
  h.clock.tick(100)
  await settle()
  slow.resolve(true)
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY'])
  h.agents[0].abort.abort()
  await settle()
  assert.equal(h.agents[0].held, false)
  assert.equal(h.pipe.types.at(-1), 'REVOKE')
})

test('jobs of a disposed owner must settle before READY', async t => {
  const h = host(t, agent('a', 'running'))
  h.wait()
  h.jobs.set('a', [{ status: 'stopping' }])
  h.events.emit('agent/disposed', { agent: h.agents.pop() })
  h.clock.tick(100)
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO'])
  h.jobs.clear()
  h.clock.tick(100)
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY'])
})

test('another maintenance owner delays READY and cancellation interrupts a pending flush', async t => {
  const a = agent('a')
  const b = agent('b')
  b.held = true
  const h = host(t, a, b)
  const pending = Promise.withResolvers()
  h.ctx.sessionPersistence.flush = () => pending.promise
  h.wait()
  await settle()
  assert.equal(a.held, false)
  assert.equal(b.held, true)
  assert.deepEqual(h.flushed, [])
  b.held = false
  h.clock.tick(100)
  await settle()
  assert.equal(a.held && b.held, true)
  h.pipe.destroy()
  await settle()
  assert.equal(a.held || b.held, false)
  pending.resolve()
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO'])
})

test('unknown work state is an explicit failure', async t => {
  const h = host(t, agent('a', 'unknown'))
  h.wait()
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO', 'ERROR'])
})

for (const service of ['sessions', 'sessionPersistence']) {
  test(`${service} flush failure releases maintenance and rejects the switch`, async t => {
    const h = host(t, agent('a'))
    h.ctx[service].flush = async () => {
      if (service === 'sessions') return false
      throw Error('disk failure')
    }
    h.wait()
    await settle()
    assert.deepEqual(h.pipe.types, ['HELLO', 'ERROR'])
    assert.equal(h.agents[0].held, false)
  })
}

test('periodic recheck revokes a hold after a missed inbox notification', async t => {
  const a = agent('a')
  const h = host(t, a)
  h.wait()
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY'])
  a.inbox.nextStep.push({})
  h.clock.tick(100)
  await settle()
  assert.deepEqual(h.pipe.types, ['HELLO', 'READY', 'REVOKE'])
  assert.equal(a.held, false)
})
