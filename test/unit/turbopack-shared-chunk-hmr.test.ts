import fs from 'node:fs'
import path from 'node:path'
import vm from 'node:vm'
import ts from 'typescript'

// The browser runtime consists of scripts that share a single scope. Load
// them in the same order as browser_runtime.rs, with no DOM or socket.
const runtimeRoot = path.join(
  __dirname,
  '../../turbopack/crates/turbopack-ecmascript-runtime/js/src'
)
const source = [
  'shared/runtime/runtime-utils.ts',
  'browser/runtime/base/runtime-base.ts',
  'shared/runtime/hmr-runtime.ts',
  'browser/runtime/base/dev-base.ts',
]
  .map((file) => fs.readFileSync(path.join(runtimeRoot, file), 'utf8'))
  .join('\n')
const runtime = new vm.Script(
  ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020 },
  }).outputText
)

function setupRuntime() {
  const listeners: [string, (message: unknown) => void][] = []
  const executions: string[] = []
  const context = vm.createContext({
    URL,
    executions,
    CHUNK_BASE_PATH: '/',
    ASSET_SUFFIX: '',
    SUPPORT_COMPONENT_CHUNKS: false,
    CHUNK_UPDATE_LISTENERS: listeners,
    BACKEND: { registerChunk() {} },
    DEV_BACKEND: {},
    _eval({ code }: { code: string }) {
      return vm.runInContext(code, context)
    },
  })
  runtime.runInContext(context)

  function subscribe(script: string, chunks: string[]) {
    context.registerChunkList({
      script,
      chunks,
      source: 'dynamic',
      version: 'initial',
    })
    const [, apply] = listeners.pop()!
    function send(update: object) {
      apply({
        type: 'partial',
        instruction: {
          type: 'ChunkListUpdate',
          merged: [{ type: 'EcmascriptMergedUpdate', ...update }],
        },
      })
    }
    return { send, remove: () => apply({ type: 'notFound' }) }
  }
  return { context, executions, subscribe }
}

function setup() {
  const { context, executions, subscribe } = setupRuntime()
  const disposed: string[] = []
  context.registerChunk(['shared.js', 'shared', () => {}])
  const load = () =>
    context.getOrInstantiateRuntimeModule('shared.js', 'shared')
  const shared = load()
  shared.hot.accept()
  shared.hot.dispose(() => disposed.push('shared'))

  function registerList(
    script: string,
    initialChunk: string | null = 'shared.js',
    strict = false
  ) {
    const chunk = initialChunk ?? 'shared.js'
    if (chunk !== 'shared.js') {
      const factories = ['shared', () => {}]
      context.registerChunk(strict ? [chunk, factories] : [chunk, ...factories])
    }
    const { send, remove } = subscribe(script, initialChunk ? [chunk] : [])
    return {
      update(change: object) {
        send({ chunks: { [chunk]: change } })
      },
      edit(version: string, chunks?: object) {
        send({
          chunks,
          entries: {
            shared: {
              code: `(({ m }) => {
                m.hot.accept()
                executions.push(${JSON.stringify(version)})
              })`,
              url: `${chunk}?id=shared`,
            },
          },
        })
      },
      remove,
    }
  }
  return { registerList, load, shared, disposed, executions }
}

describe('Turbopack HMR with a shared chunk', () => {
  const removeChunk = { type: 'deleted', modules: ['shared'] }

  it.each([false, true])(
    'uses a fallback for a new import only if its factory is missing (preloaded: %s)',
    (preloaded) => {
      const { context, executions, subscribe } = setupRuntime()
      // The list already covers shared.js through other routes, even if none
      // of those routes have been visited. Only the importer changes.
      const list = subscribe('list.js', ['a.js', 'shared.js'])
      context.registerChunk(['a.js', 'a', () => {}])
      const loadA = () => context.getOrInstantiateRuntimeModule('a.js', 'a')
      loadA().hot.accept()
      const loadShared = () =>
        context.getOrInstantiateRuntimeModule('shared.js', 'shared')
      const initialFactory = () => {}
      if (preloaded) {
        context.registerChunk(['shared.js', 'shared', initialFactory])
      }
      const original = preloaded ? loadShared() : undefined
      original?.hot.accept()

      list.send({
        entries: {
          a: {
            code: `((ctx) => {
              ctx.m.hot.accept()
              ctx.m.exports = ctx.r('shared')
            })`,
            url: 'a.js?id=a',
          },
          shared: {
            code: `(() => executions.push('fallback'))`,
            url: 'shared.js?id=shared',
            fallback: 'shared.js',
          },
        },
      })

      const shared = loadShared()
      expect(loadA().exports).toBe(shared.exports)
      expect(executions).toEqual(preloaded ? [] : ['fallback'])
      if (preloaded) {
        expect(shared).toBe(original)
        expect(vm.runInContext('moduleFactories.get("shared")', context)).toBe(
          initialFactory
        )
      }

      const other = subscribe('other-list.js', ['shared.js'])
      list.remove()
      expect(shared.hot.active).toBe(true)
      other.remove()
      expect(shared.hot.active).toBe(false)
    }
  )

  it.each(['shared.js', 'other.js'])(
    'applies each factory once when a second list reports it from %s',
    async (chunk) => {
      const { registerList, load, executions } = setup()
      const a = registerList('a.js')
      const b = registerList('b.js', chunk)

      a.edit('v2')
      expect(executions).toEqual(['v2'])
      const updated = load()
      // Separate WebSocket messages can arrive on different event loop turns.
      await new Promise<void>((resolve) => setImmediate(resolve))
      b.edit('v2')
      expect(executions).toEqual(['v2'])
      expect(load()).toBe(updated)

      b.edit('v3')
      a.edit('v3')
      a.edit('v2')
      b.edit('v2')
      expect(executions).toEqual(['v2', 'v3', 'v2'])

      a.remove()
      b.edit('v4')
      expect(executions).toEqual(['v2', 'v3', 'v2', 'v4'])
    }
  )

  it.each([false, true])(
    'applies an edit once when another list gains the chunk (addition first: %s)',
    (additionFirst) => {
      const { registerList, load, shared, executions } = setup()
      const owner = registerList('a.js')
      const newcomer = registerList('b.js', null)
      const add = () =>
        newcomer.edit('v2', {
          'shared.js': { type: 'added', modules: ['shared'] },
        })
      if (additionFirst) add()
      owner.edit('v2')
      if (!additionFirst) add()

      owner.remove()
      expect(load()).not.toBe(shared)
      expect(executions).toEqual(['v2'])
    }
  )

  it.each([false, true])(
    'keeps a second owner after the first list disappears (strict: %s)',
    (strict) => {
      const { registerList, load, shared, disposed, executions } = setup()
      const a = registerList('a.js')
      const b = registerList('b.js', 'other.js', strict)
      a.remove()
      expect(disposed).toEqual([])
      expect(load()).toBe(shared)

      b.edit('v2')
      expect(executions).toEqual(['v2'])
      expect(disposed).toEqual(['shared'])
    }
  )

  it('still moves a module when the new chunk repeats an applied edit', () => {
    const { registerList, load, executions } = setup()
    const a = registerList('a.js')
    const b = registerList('b.js')
    a.edit('v2')
    const updated = load()
    b.edit('v2', {
      'shared.js': removeChunk,
      'other.js': { type: 'added', modules: ['shared'] },
    })
    a.remove()
    expect(executions).toEqual(['v2'])
    expect(load()).toBe(updated)
    b.remove()
    expect(updated.hot.active).toBe(false)
  })

  it('keeps the module alive until the last list drops the chunk', () => {
    const { registerList, load, shared, disposed } = setup()
    const b = registerList('b.js')
    const c = registerList('c.js')
    const a = registerList('a.js')

    a.update(removeChunk)
    expect(disposed).toEqual([])
    expect(load()).toBe(shared)
    b.update(removeChunk)
    expect(disposed).toEqual([])
    c.update(removeChunk)
    expect(disposed).toEqual(['shared'])
  })

  it('tracks a chunk added back to a list by HMR', () => {
    const { registerList, disposed } = setup()
    const a = registerList('a.js')
    const b = registerList('b.js')
    a.update(removeChunk)
    a.update({ type: 'added', modules: ['shared'] })
    b.update(removeChunk)
    expect(disposed).toEqual([])
    a.remove()
    expect(disposed).toEqual(['shared'])
  })

  it('disposes a deleted module once even if two lists report it', () => {
    const { registerList, disposed } = setup()
    const a = registerList('a.js')
    const b = registerList('b.js')
    const removeModule = { type: 'partial', deleted: ['shared'] }
    a.update(removeModule)
    expect(disposed).toEqual(['shared'])
    b.update(removeModule)
    expect(disposed).toEqual(['shared'])
  })
})
