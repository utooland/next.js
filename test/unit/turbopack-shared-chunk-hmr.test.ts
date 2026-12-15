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

function setup() {
  const listeners: [string, (message: unknown) => void][] = []
  const context = vm.createContext({
    URL,
    CHUNK_BASE_PATH: '/',
    ASSET_SUFFIX: '',
    SUPPORT_COMPONENT_CHUNKS: false,
    CHUNK_UPDATE_LISTENERS: listeners,
    BACKEND: { registerChunk() {} },
    DEV_BACKEND: {},
    _eval() {
      throw new Error('No module factories should change in this test')
    },
  })
  runtime.runInContext(context)

  const disposed: string[] = []
  context.registerChunk(['shared.js', 'shared', () => {}])
  const load = () =>
    context.getOrInstantiateRuntimeModule('shared.js', 'shared')
  const shared = load()
  shared.hot.dispose(() => disposed.push('shared'))

  function registerList(script: string) {
    context.registerChunkList({
      script,
      chunks: ['shared.js'],
      source: 'dynamic',
      version: 'initial',
    })
    const [, apply] = listeners.pop()!
    return {
      update(change: object) {
        apply({
          type: 'partial',
          instruction: {
            type: 'ChunkListUpdate',
            merged: [
              {
                type: 'EcmascriptMergedUpdate',
                chunks: { 'shared.js': change },
              },
            ],
          },
        })
      },
      remove: () => apply({ type: 'notFound' }),
    }
  }
  return { registerList, load, shared, disposed }
}

describe('Turbopack HMR with a shared chunk', () => {
  const removeChunk = { type: 'deleted', modules: ['shared'] }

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
