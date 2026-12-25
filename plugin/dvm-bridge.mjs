// Cordis profile plugin. No DSH package imports, installation paths or version names.
import { lstatSync, readFileSync, realpathSync } from 'node:fs'
import { createConnection } from 'node:net'
import { join } from 'node:path'

export const inject = ['agents', 'jobs', 'sessions', 'sessionPersistence', 'profileContext']

// Refuse unknown API shapes. A session without its published agent could be
// starting up or winding down. Let it finish before claiming any other agent.
function snapshot(ctx, step, seenOwners) {
  const agents = ctx.agents.list()
  const sessions = ctx.sessions.list()
  if (!Array.isArray(agents) || !Array.isArray(sessions)) throw Error('无法枚举 Agent 或会话')
  if (step && !agents.includes(step.agent)) return
  if (agents.length !== sessions.length) return
  const owners = new Set()
  for (const agent of agents) {
    if (typeof agent.id !== 'string' || !agent.id || owners.has(agent.id) ||
        !['idle', 'running'].includes(agent.status) ||
        typeof agent.runMaintenance !== 'function' ||
        !Array.isArray(agent.inbox.nextTurn) || !Array.isArray(agent.inbox.nextStep)) {
      throw Error('Agent 接口或状态未知')
    }
    if (agent.session.id !== agent.id || !sessions.includes(agent.session)) return
    owners.add(agent.id)
    seenOwners.add(agent.id)
    if (agent.inbox.nextTurn.length || agent.inbox.nextStep.length) return
    // A parent may be waiting on its child. Never park a subset of running
    // agents. Only the last runner can be held, before a step with no claims.
    if (agent.status !== (agent === step?.agent ? 'running' : 'idle')) return
  }
  // Agent disposal starts job cancellation, but settlement is asynchronous.
  // Keep checking retired owners until this request ends.
  for (const owner of [undefined, ...seenOwners]) {
    const jobs = ctx.jobs.list(owner)
    if (!Array.isArray(jobs)) throw Error('作业接口不兼容')
    for (const job of jobs) {
      if (job.status === 'running' || job.status === 'stopping') return
      if (!['completed', 'killed', 'failed'].includes(job.status)) throw Error('作业状态未知')
    }
  }
  return { agents, sessions }
}

// Each attempt owns a separate release promise. Late completions (e.g. a
// slow session flush) must never authorize a revoked or disconnected attempt.
function waitForBoundary(ctx, mode, send, fail) {
  let active
  let stopped = false
  const listeners = []
  const seenOwners = new Set()

  function release() {
    const previous = active
    if (!previous) return
    active = undefined
    previous.resolve()
    if (previous.ready) send('REVOKE')
  }

  function stop() {
    if (stopped) return
    stopped = true
    release()
    for (const off of listeners) {
      try { off() } catch { ctx.logger?.warn('dvm-bridge 移除监听器失败') }
    }
  }

  function error(message) {
    if (stopped) return
    stop()
    fail(message)
  }

  function unchanged(view, step) {
    const current = snapshot(ctx, step, seenOwners)
    return current && current.agents.length === view.agents.length &&
      current.agents.every(a => view.agents.includes(a)) &&
      current.sessions.every(s => view.sessions.includes(s))
  }

  async function flush(attempt, view, step) {
    try {
      const results = await Promise.all(view.sessions.map(s => ctx.sessions.flush(s)))
      if (!results.every(result => result === true)) throw Error()
      if (stopped || attempt !== active) return
      // A telemetry listener can also acknowledge session/flush. Require
      // the persistence provider's barrier over all open writers as well.
      await ctx.sessionPersistence.flush()
      if (stopped || attempt !== active) return
      if (!unchanged(view, step)) {
        release()
        return
      }
      attempt.recheck = () => unchanged(view, step)
      attempt.ready = true
      send('READY')
    } catch {
      error('会话持久化失败或无法复核 Agent 状态')
    }
  }

  function attemptHold(step) {
    if (stopped || active) return
    try {
      const view = snapshot(ctx, step, seenOwners)
      if (!view) return
      const attempt = active = Promise.withResolvers()
      function hold(signal) {
        if (signal.aborted) {
          release()
          return
        }
        const abort = () => { if (attempt === active) release() }
        signal.addEventListener('abort', abort, { once: true })
        return attempt.promise.finally(() => signal.removeEventListener('abort', abort))
      }
      const pause = step && hold(step.signal)
      for (const agent of view.agents) {
        if (attempt !== active || agent === step?.agent) continue
        let started = false
        let task
        try {
          // runMaintenance claims the idle phase synchronously or throws
          // when another maintenance task already owns it.
          task = agent.runMaintenance(signal => {
            started = true
            return hold(signal)
          })
        } catch {
          release()
          return
        }
        task.then(() => {
          if (attempt === active) error('Agent 提前结束维护')
        }, () => {
          if (attempt === active) error('Agent 维护失败')
        })
        if (!started) throw Error()
      }
      if (attempt === active) void flush(attempt, view, step)
      return pause
    } catch {
      error('Desktop 协作接口不兼容或工作状态未知')
    }
  }

  try {
    if (typeof ctx.sessions.flush !== 'function' ||
        typeof ctx.sessionPersistence.flush !== 'function') throw Error()
    for (const name of ['agent/created', 'agent/disposed']) {
      listeners.push(ctx.on(name, ({ agent }) => {
        release()
        seenOwners.add(agent.id)
      }))
    }
    for (const name of ['agent/inbox/inserted',
      'agent/inbox/claimed', 'session/created', 'session/disposed', 'session/event']) {
      listeners.push(ctx.on(name, release))
    }
    listeners.push(ctx.jobs.events.subscribe({ owners: 'all' }, event => {
      release()
      const owner = event?.job?.owner ?? event?.owner
      if (owner !== undefined) seenOwners.add(owner)
    }))
    listeners.push(ctx.on('agent/status', ({ status }) => {
      release()
      if (status === 'idle') attemptHold()
    }))
    if (mode === 'safe') {
      listeners.push(ctx.on('agent/pre-step', async (step, next) => {
        if (!Array.isArray(step.messages)) error('无法核实已领取的消息')
        else if (!step.messages.length) await attemptHold(step)
        return next()
      }))
    }
    if (listeners.some(off => typeof off !== 'function')) throw Error()
    // Maintenance can end without a status transition. Recheck even while
    // holding, in case a provider changed state without publishing an event.
    const retry = setInterval(() => {
      try {
        if (active?.ready && !active.recheck()) release()
        else attemptHold()
      } catch {
        error('无法复核 Agent 状态')
      }
    }, 100)
    retry.unref()
    listeners.push(() => clearInterval(retry))
    attemptHold()
  } catch {
    error('Desktop 缺少 Agent、作业或会话接口')
  }
  return stop
}

function samePath(left, right) {
  const fold = value => value.replace(/[A-Z]/g, ch => ch.toLowerCase())
  return typeof left === 'string' && fold(left) === fold(right)
}

function identity(ctx) {
  const { name, home, dir } = ctx.profileContext
  const profile = realpathSync.native(dir)
  if (name !== 'desktop' || !samePath(profile, realpathSync.native(join(home, 'profiles', 'desktop')))) {
    throw Error('不是活动的 Desktop profile')
  }
  return { pid: process.pid, home: realpathSync.native(home), profile }
}

const limit = 16 * 1024

// One WAIT per connection. CLI owns the pipe, its ACL and the one-use
// ticket. Never disclose Host paths until the ticket and identity match.
function handle(socket, ctx, boot, ticket) {
  let stop
  let id
  let buffer = Buffer.alloc(0)
  function send(type, detail) {
    if (!socket.writable) return
    const line = JSON.stringify({ v: 1, id, type, ...detail })
    if (Buffer.byteLength(line) > limit || !socket.write(line + '\n')) socket.destroy()
  }
  function fail(message) {
    send('ERROR', { message })
    socket.destroySoon()
  }
  function cancel() {
    stop?.()
    socket.destroy()
  }
  socket.on('error', cancel).on('close', cancel).on('end', cancel)
  socket.setTimeout(3000, cancel)
  socket.on('data', chunk => {
    if (id || buffer.length + chunk.length > limit + 1) return cancel()
    buffer = Buffer.concat([buffer, chunk])
    const newline = buffer.indexOf(10)
    if (newline < 0) return
    if (newline !== buffer.length - 1) return cancel()
    try {
      const req = JSON.parse(new TextDecoder('utf8', { fatal: true }).decode(buffer))
      if (typeof req.id !== 'string' || !/^[0-9a-f]{32}$/.test(req.id)) return cancel()
      const file = lstatSync(ticket)
      if (!file.isFile() || file.size > 32 || readFileSync(ticket, 'utf8') !== req.id) return cancel()
      id = req.id
      const host = identity(ctx)
      if (req.v !== 1 || req.type !== 'WAIT' || !['safe', 'wait'].includes(req.mode) ||
          req.pid !== host.pid || !samePath(req.home, host.home) || !samePath(req.profile, host.profile) ||
          host.home !== boot.home || host.profile !== boot.profile) {
        return fail('协议、Host 或活动 profile 不匹配')
      }
      socket.setTimeout(0)
      send('HELLO', host)
      if (socket.writable) stop = waitForBoundary(ctx, req.mode, send, fail)
    } catch {
      cancel()
    }
  })
  return cancel
}

export function apply(ctx) {
  if (process.platform === 'win32') start(ctx, createConnection)
}

export function start(ctx, connect) {
  let boot
  try {
    boot = identity(ctx)
  } catch {
    ctx.logger.warn('dvm-bridge 无法核实 Desktop profile，已禁用协作')
    return
  }
  const ticket = join(boot.home, `.dvm-bridge-${boot.pid}.ticket`)
  const path = `\\\\.\\pipe\\dvm-bridge-v1-${boot.pid}`
  ctx.effect(() => {
    let cancel
    const probe = setInterval(() => {
      if (cancel) return
      try {
        if (!lstatSync(ticket, { throwIfNoEntry: false })?.isFile()) return
      } catch {
        return
      }
      const socket = connect(path)
      socket.unref()
      cancel = handle(socket, ctx, boot, ticket)
      socket.on('close', () => { cancel = undefined })
    }, 500)
    probe.unref()
    return () => {
      clearInterval(probe)
      cancel?.()
    }
  })
}
