// Disposable Windows CLI fixture. Load the module installed into the active
// version by dvm, and exercise the real pipe, ticket and cancellation path.
import { existsSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'

const home = process.env.DSH_HOME
if (!home || !process.env.DVM_DSH_CMDLINE_MARKER) throw Error('isolated fixture required')
const dir = join(home, 'profiles', 'desktop')
const { apply } = await import(pathToFileURL(join(dir, 'dvm-bridge.mjs')).href)
const mark = name => writeFileSync(join(home, name), '1')
const session = { id: 'fake' }
const agent = {
  id: session.id, session, status: 'idle', inbox: { nextTurn: [], nextStep: [] },
  async runMaintenance(fn) {
    try {
      await fn(new AbortController().signal)
    } finally {
      mark('released')
    }
  }
}
apply({
  profileContext: { name: 'desktop', home, dir },
  logger: console,
  effect: fn => fn(),
  on: () => () => {},
  agents: { list: () => [agent] },
  jobs: { list: () => [], events: { subscribe: () => () => {} } },
  sessionPersistence: { flush: async () => {} },
  sessions: {
    list: () => [session],
    async flush() {
      mark('flushing')
      if (existsSync(join(home, 'block'))) await new Promise(() => {})
      return !existsSync(join(home, 'fail'))
    }
  }
})
mark('started')
setTimeout(() => process.exit(1), 120_000)
