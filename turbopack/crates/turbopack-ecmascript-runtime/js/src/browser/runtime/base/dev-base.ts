/// <reference path="../../../shared/runtime/dev-globals.d.ts" />
/// <reference path="../../../shared/runtime/dev-protocol.d.ts" />
/// <reference path="../../../shared/runtime/hmr-runtime.ts" />

interface TurbopackDevContext extends TurbopackBrowserBaseContext<HotModule> {
  m: HotModule
  k: RefreshContext
  H: (id: ModuleId, original: EsmNamespaceObject) => EsmNamespaceObject
}

const devContextPrototype = Context.prototype as TurbopackDevContext

/**
 * This file contains runtime types and functions that are shared between all
 * Turbopack *development* ECMAScript runtimes.
 *
 * It will be appended to the runtime code of each runtime right after the
 * shared runtime utils.
 */
/* eslint-disable @typescript-eslint/no-unused-vars */

devContextPrototype.c = moduleCache

// Assign browser's runtime modules to shared HMR state
runtimeModules = new Set()

// Set flag to indicate we use ModuleWithDirection
createModuleWithDirectionFlag = true

// This file must not use `import` and `export` statements. Otherwise, it
// becomes impossible to augment interfaces declared in `<reference>`d files
// (e.g. `Module`). Hence, the need for `import()` here.
type RefreshRuntimeGlobals =
  import('@next/react-refresh-utils/dist/runtime').RefreshRuntimeGlobals

declare var $RefreshHelpers$: RefreshRuntimeGlobals['$RefreshHelpers$']
declare var $RefreshReg$: RefreshRuntimeGlobals['$RefreshReg$']
declare var $RefreshSig$: RefreshRuntimeGlobals['$RefreshSig$']
declare var $RefreshInterceptModuleExecution$: RefreshRuntimeGlobals['$RefreshInterceptModuleExecution$']

type RefreshContext = {
  register: RefreshRuntimeGlobals['$RefreshReg$']
  signature: RefreshRuntimeGlobals['$RefreshSig$']
  registerExports: typeof registerExportsAndSetupBoundaryForReactRefresh
}

type RefreshHelpers = RefreshRuntimeGlobals['$RefreshHelpers$']

function unwrapAsyncExports<T>(exports: T): T {
  if (
    typeof isAsyncModuleExt === 'function' &&
    exports != null &&
    typeof exports === 'object' &&
    isAsyncModuleExt(exports)
  ) {
    return exports[turbopackExports] as T
  }
  return exports
}

// A facade can outlive its self-accepted locals. Its normal import handles
// evaluation and top-level await. Getters need the current exports synchronously.
devContextPrototype.H = function (id, original) {
  // Reading an old namespace after disposal must not re-create a removed module.
  if (!this.m.hot.active) return original
  if (original === undefined) {
    // A cycle can read this getter before the facade's import has run.
    return unwrapAsyncExports(
      getOrInstantiateModuleFromParent(id, this.m).exports
    )
  }
  return unwrapAsyncExports(
    getCachedModule(moduleCache, id)?.exports ?? original
  )
}

type ModuleFactory = (
  this: Module['exports'],
  context: TurbopackDevContext
) => unknown

interface DevRuntimeBackend {
  reloadChunk?: (chunkUrl: ChunkUrl) => Promise<void>
  unloadChunk?: (chunkUrl: ChunkUrl) => void
  restart: () => void
}

type DevChunkList = ChunkList & {
  version: string
}

/**
 * Map from module ID to the chunks that contain this module.
 *
 * In HMR, we need to keep track of which modules are contained in which so
 * chunks. This is so we don't eagerly dispose of a module when it is removed
 * from chunk A, but still exists in chunk B.
 */
const moduleChunksMap: Map<ModuleId, Set<ChunkPath>> = new Map()
/**
 * Map from a chunk path to all modules it contains.
 */
const chunkModulesMap: Map<ChunkPath, Set<ModuleId>> = new Map()
/**
 * Chunk lists that contain a runtime. When these chunk lists receive an update
 * that can't be reconciled with the current state of the page, we need to
 * reload the runtime entirely.
 */
const runtimeChunkLists: Set<ChunkListPath> = new Set()
/**
 * Map from a chunk list to the chunk paths it contains.
 */
const chunkListChunksMap: Map<ChunkListPath, Set<ChunkPath>> = new Map()
/**
 * Map from a chunk path to the chunk lists it belongs to.
 */
const chunkChunkListsMap: Map<ChunkPath, Set<ChunkListPath>> = new Map()

/**
 * Gets or instantiates a runtime module.
 */
// @ts-ignore
function getOrInstantiateRuntimeModule(
  chunkPath: ChunkPath | undefined,
  moduleId: ModuleId
): HotModule {
  return (
    getCachedModule(moduleCache, moduleId) ??
    instantiateModule(moduleId, SourceType.Runtime, chunkPath)
  )
}

/**
 * Retrieves a module from the cache, or instantiate it if it is not cached.
 */
// @ts-ignore Defined in `runtime-utils.ts`
const getOrInstantiateModuleFromParent: GetOrInstantiateModuleFromParent<
  HotModule
> = (id, sourceModule) => {
  if (!sourceModule.hot.active) {
    console.warn(
      `Unexpected import of module ${id} from module ${sourceModule.id}, which was deleted by an HMR update`
    )
  }

  if (sourceModule.children.indexOf(id) === -1) {
    sourceModule.children.push(id)
  }

  const module = getCachedModule(moduleCache, id)
  if (module) {
    if (module.parents.indexOf(sourceModule.id) === -1) {
      module.parents.push(sourceModule.id)
    }

    return module
  }

  return instantiateModule(id, SourceType.Parent, sourceModule.id)
}

function DevContext(
  this: TurbopackDevContext,
  module: HotModule,
  exports: Exports,
  refresh: RefreshContext
) {
  Context.call(this, module, exports)
  this.k = refresh
}
DevContext.prototype = Context.prototype

type DevContextConstructor = {
  new (
    module: HotModule,
    exports: Exports,
    refresh: RefreshContext
  ): TurbopackDevContext
}

const DUMMY_REFRESH_CONTEXT = {
  register: (_type: unknown, _id: unknown) => {},
  signature: () => (_type: unknown) => {},
  registerExports: (_module: unknown, _helpers: unknown) => {},
}

/**
 * NOTE(alexkirsz) Webpack has a "module execution" interception hook that
 * Next.js' React Refresh runtime hooks into to add module context to the
 * refresh registry. The returned cleanup restores the previous registry.
 */
function interceptDevModuleExecution(
  module: HotModule
): (() => void) | undefined {
  if (typeof globalThis.$RefreshInterceptModuleExecution$ === 'function') {
    return globalThis.$RefreshInterceptModuleExecution$(module.id)
  }
  return undefined
}

/**
 * Creates the module's context. When the execution was intercepted,
 * `$RefreshReg$` and `$RefreshSig$` already belong to this module.
 */
function createDevModuleContext(
  module: HotModule,
  exports: Exports,
  intercepted: boolean
): TurbopackDevContext {
  return new (DevContext as unknown as DevContextConstructor)(
    module,
    exports,
    intercepted
      ? {
          register: globalThis.$RefreshReg$,
          signature: globalThis.$RefreshSig$,
          registerExports: registerExportsAndSetupBoundaryForReactRefresh,
        }
      : // If the react refresh hooks are not installed we need to bind dummy functions.
        // This is expected when running in a Web Worker.  It is also common in some of
        // our test environments.
        DUMMY_REFRESH_CONTEXT
  )
}

/**
 * This is adapted from https://github.com/vercel/next.js/blob/3466862d9dc9c8bb3131712134d38757b918d1c0/packages/react-refresh-utils/internal/ReactRefreshModule.runtime.ts
 */
function registerExportsAndSetupBoundaryForReactRefresh(
  module: HotModule,
  helpers: RefreshHelpers
) {
  const currentExports = unwrapAsyncExports(module.exports)
  const prevExports = module.hot.data.prevExports ?? null

  helpers.registerExportsForReactRefresh(currentExports, module.id)

  // A module can be accepted automatically based on its exports, e.g. when
  // it is a Refresh Boundary.
  if (helpers.isReactRefreshBoundary(currentExports)) {
    // Save the previous exports on update, so we can compare the boundary
    // signatures.
    module.hot.dispose((data) => {
      data.prevExports = currentExports
    })
    // Unconditionally accept an update to this module, we'll check if it's
    // still a Refresh Boundary later.
    module.hot.accept()

    // This field is set when the previous version of this module was a
    // Refresh Boundary, letting us know we need to check for invalidation or
    // enqueue an update.
    if (prevExports !== null) {
      // A boundary can become ineligible if its exports are incompatible
      // with the previous exports.
      //
      // For example, if you add/remove/change exports, we'll want to
      // re-execute the importing modules, and force those components to
      // re-render. Similarly, if you convert a class component to a
      // function, we want to invalidate the boundary.
      if (
        helpers.shouldInvalidateReactRefreshBoundary(
          helpers.getRefreshBoundarySignature(prevExports),
          helpers.getRefreshBoundarySignature(currentExports)
        )
      ) {
        module.hot.invalidate()
      } else {
        helpers.scheduleUpdate()
      }
    }
  } else {
    // Since we just executed the code for the module, it's possible that the
    // new exports made it ineligible for being a boundary.
    // We only care about the case when we were _previously_ a boundary,
    // because we already accepted this update (accidental side effect).
    const isNoLongerABoundary = prevExports !== null
    if (isNoLongerABoundary) {
      module.hot.invalidate()
    }
  }
}

/**
 * Adds, deletes, and moves modules between chunks. This must happen before the
 * dispose phase as it needs to know which modules were removed from all chunks,
 * which we can only compute *after* taking care of added and moved modules.
 */
function updateChunksPhase(
  chunksAddedModules: Map<ChunkPath, Set<ModuleId>>,
  chunksDeletedModules: Map<ChunkPath, Set<ModuleId>>
): { disposedModules: Set<ModuleId> } {
  for (const [chunkPath, addedModuleIds] of chunksAddedModules) {
    for (const moduleId of addedModuleIds) {
      addModuleToChunk(moduleId, chunkPath)
    }
  }

  const disposedModules: Set<ModuleId> = new Set()
  for (const [chunkPath, addedModuleIds] of chunksDeletedModules) {
    for (const moduleId of addedModuleIds) {
      if (removeModuleFromChunk(moduleId, chunkPath)) {
        disposedModules.add(moduleId)
      }
    }
  }

  return { disposedModules }
}

function applyUpdate(chunkListPath: ChunkListPath, update: PartialUpdate) {
  switch (update.type) {
    case 'ChunkListUpdate':
      applyChunkListUpdate(chunkListPath, update)
      break
    default:
      invariant(update, (update) => `Unknown update type: ${update.type}`)
  }
}

function applyChunkListUpdate(
  chunkListPath: ChunkListPath,
  update: ChunkListUpdate
) {
  if (update.merged != null) {
    for (const merged of update.merged) {
      switch (merged.type) {
        case 'EcmascriptMergedUpdate':
          applyEcmascriptMergedUpdate(chunkListPath, merged)
          break
        default:
          invariant(merged, (merged) => `Unknown merged type: ${merged.type}`)
      }
    }
  }

  if (update.chunks != null) {
    for (const [chunkPath, chunkUpdate] of Object.entries(
      update.chunks
    ) as Array<[ChunkPath, ChunkUpdate]>) {
      const chunkUrl = getChunkRelativeUrl(chunkPath)

      switch (chunkUpdate.type) {
        case 'added':
          BACKEND.loadChunkCached(SourceType.Update, chunkUrl)
          break
        case 'total':
          DEV_BACKEND.reloadChunk?.(chunkUrl)
          break
        case 'deleted':
          DEV_BACKEND.unloadChunk?.(chunkUrl)
          break
        case 'partial':
          invariant(
            chunkUpdate.instruction,
            (instruction) =>
              `Unknown partial instruction: ${JSON.stringify(instruction)}.`
          )
          break
        default:
          invariant(
            chunkUpdate,
            (chunkUpdate) => `Unknown chunk update type: ${chunkUpdate.type}`
          )
      }
    }
  }
}

// The same edit can arrive in separate messages from different chunk lists.
// Compare the active factory's code, since each chunk can give it a different URL.
const hotFactorySources = new WeakMap<Function, ModuleFactoryString>()

function applyEcmascriptMergedUpdate(
  chunkListPath: ChunkListPath,
  update: EcmascriptMergedUpdate
) {
  // Browser-specific chunk management phase
  const { entries = {}, chunks = {} } = update
  const { added, modified, chunksAdded, chunksDeleted } = computeChangedModules(
    entries,
    chunks,
    chunkModulesMap
  )
  // A deleted chunk left this list. Other loaded lists can still use it.
  // Partial updates, in contrast, change the contents of the chunk itself.
  for (const path of chunksAdded.keys()) {
    if (chunks[path].type === 'added') addChunkToList(chunkListPath, path)
  }
  for (const path of chunksDeleted.keys()) {
    if (chunks[path].type === 'deleted') {
      if (!removeChunkFromList(chunkListPath, path)) {
        chunksDeleted.delete(path)
      }
    }
  }
  for (const id of Object.keys(entries) as ModuleId[]) {
    const entry = entries[id]
    const factory = moduleFactories.get(id)
    if (entry.fallback != null) {
      // The entry list includes unvisited routes. When an import starts using
      // one of their chunks, install missing factories without invalidating
      // any modules already running. Record moves before deleting old owners.
      addModuleToChunk(id, entry.fallback)
      modified.delete(id)
      if (factory) added.delete(id)
      else added.set(id, entry)
    } else if (added.has(id) && moduleCache.has(id)) {
      // Another list already runs this module. Only its edit can invalidate
      // the instance. Replacing the factory here would mask that edit.
      added.delete(id)
    } else if (factory && hotFactorySources.get(factory) === entry.code) {
      added.delete(id)
      modified.delete(id)
    }
  }
  const { disposedModules } = updateChunksPhase(chunksAdded, chunksDeleted)

  // Use shared HMR update implementation
  applyEcmascriptMergedUpdateShared({
    added,
    modified,
    disposedModules,
    evalModuleEntry(entry) {
      const factory = _eval(entry)
      hotFactorySources.set(factory, entry.code)
      return factory
    },
    instantiateModule, // now wraps shared logic
    applyModuleFactoryName,
    autoAcceptRootModules: false,
  })
}

function handleApply(chunkListPath: ChunkListPath, update: ServerMessage) {
  switch (update.type) {
    case 'partial': {
      applyUpdate(chunkListPath, update.instruction)
      break
    }
    case 'restart': {
      // This indicates that there is no way to apply the update to the
      // current state of the application, and that the application must be
      // restarted.
      DEV_BACKEND.restart()
      break
    }
    case 'notFound': {
      // This indicates that the chunk list no longer exists: either the dynamic import which created it was removed,
      // or the page itself was deleted.
      // If it is a dynamic import, we simply discard all modules that the chunk has exclusive access to.
      // If it is a runtime chunk list, we restart the application.
      if (runtimeChunkLists.has(chunkListPath)) {
        DEV_BACKEND.restart()
      } else {
        disposeChunkList(chunkListPath)
      }
      break
    }
    default:
      throw new Error(`Unknown update type: ${update.type}`)
  }
}

/**
 * Removes a module from a chunk.
 * Returns `true` if there are no remaining chunks including this module.
 */
function removeModuleFromChunk(
  moduleId: ModuleId,
  chunkPath: ChunkPath
): boolean {
  // Multiple lists can report the same partial update.
  const moduleChunks = moduleChunksMap.get(moduleId)
  if (!moduleChunks?.delete(chunkPath)) return false

  const chunkModules = chunkModulesMap.get(chunkPath)!
  chunkModules.delete(moduleId)

  const noRemainingModules = chunkModules.size === 0
  if (noRemainingModules) {
    chunkModulesMap.delete(chunkPath)
  }

  const noRemainingChunks = moduleChunks.size === 0
  if (noRemainingChunks) {
    moduleChunksMap.delete(moduleId)
  }

  return noRemainingChunks
}

function addChunkToList(list: ChunkListPath, chunk: ChunkPath) {
  chunkListChunksMap.get(list)!.add(chunk)
  let lists = chunkChunkListsMap.get(chunk)
  if (!lists) chunkChunkListsMap.set(chunk, (lists = new Set()))
  lists.add(list)
}

/** Returns true when the chunk no longer belongs to any loaded list. */
function removeChunkFromList(list: ChunkListPath, chunk: ChunkPath): boolean {
  chunkListChunksMap.get(list)?.delete(chunk)
  const lists = chunkChunkListsMap.get(chunk)
  if (!lists?.delete(list) || lists.size > 0) return false
  chunkChunkListsMap.delete(chunk)
  return true
}

/**
 * Disposes of a chunk list and its corresponding exclusive chunks.
 */
function disposeChunkList(chunkListPath: ChunkListPath): boolean {
  const chunkPaths = chunkListChunksMap.get(chunkListPath)
  if (chunkPaths == null) {
    return false
  }
  for (const chunkPath of chunkPaths) {
    if (removeChunkFromList(chunkListPath, chunkPath)) {
      disposeChunk(chunkPath)
    }
  }
  chunkListChunksMap.delete(chunkListPath)

  // We must also dispose of the chunk list's chunk itself to ensure it may
  // be reloaded properly in the future.
  const chunkListUrl = getChunkRelativeUrl(chunkListPath)

  DEV_BACKEND.unloadChunk?.(chunkListUrl)

  return true
}

/**
 * Disposes of a chunk and its corresponding exclusive modules.
 *
 * @returns Whether the chunk was disposed of.
 */
function disposeChunk(chunkPath: ChunkPath): boolean {
  const chunkUrl = getChunkRelativeUrl(chunkPath)
  // This should happen whether the chunk has any modules in it or not.
  // For instance, CSS chunks have no modules in them, but they still need to be unloaded.
  DEV_BACKEND.unloadChunk?.(chunkUrl)

  const chunkModules = chunkModulesMap.get(chunkPath)
  if (chunkModules == null) {
    return false
  }
  chunkModulesMap.delete(chunkPath)

  for (const moduleId of chunkModules) {
    const moduleChunks = moduleChunksMap.get(moduleId)!
    moduleChunks.delete(chunkPath)

    const noRemainingChunks = moduleChunks.size === 0
    if (noRemainingChunks) {
      moduleChunksMap.delete(moduleId)
      disposeModule(moduleId, 'clear')
      availableModules.delete(moduleId)
    }
  }

  return true
}

/**
 * Adds a module to a chunk.
 */
function addModuleToChunk(moduleId: ModuleId, chunkPath: ChunkPath) {
  let moduleChunks = moduleChunksMap.get(moduleId)
  if (!moduleChunks) {
    moduleChunks = new Set([chunkPath])
    moduleChunksMap.set(moduleId, moduleChunks)
  } else {
    moduleChunks.add(chunkPath)
  }

  let chunkModules = chunkModulesMap.get(chunkPath)
  if (!chunkModules) {
    chunkModules = new Set([moduleId])
    chunkModulesMap.set(chunkPath, chunkModules)
  } else {
    chunkModules.add(moduleId)
  }
}

/**
 * Marks a chunk list as a runtime chunk list. There can be more than one
 * runtime chunk list. For instance, integration tests can have multiple chunk
 * groups loaded at runtime, each with its own chunk list.
 */
function markChunkListAsRuntime(chunkListPath: ChunkListPath) {
  runtimeChunkLists.add(chunkListPath)
}

// A factory is installed once, but HMR must track every chunk that owns it.
// Strict-mode factories can be nested at the start of the registration.
function registerChunkModules(
  path: ChunkPath,
  factories: CompressedModuleFactories,
  offset: number
) {
  for (let i = offset; i < factories.length; i++) {
    const item = factories[i]
    if (Array.isArray(item)) registerChunkModules(path, item, 0)
    else if (typeof item !== 'function') addModuleToChunk(item, path)
  }
}

function registerChunk(registration: ChunkRegistration | RuntimeParams) {
  // An inlined entry-only registration is a bare params object (no source chunk).
  if (!Array.isArray(registration)) {
    return BACKEND.registerChunk(undefined, registration)
  }
  const chunk = getChunkFromRegistration(registration[0]) as
    | ChunkPath
    | ChunkScript
  if (SUPPORT_COMPONENT_CHUNKS) {
    markChunkComponentsAvailable(chunk)
  }
  if (registration.length === 2 && !Array.isArray(registration[1])) {
    return BACKEND.registerChunk(chunk, registration[1] as RuntimeParams)
  }
  const factories = registration as CompressedModuleFactories
  installCompressedModuleFactories(factories, 1)
  registerChunkModules(getPathFromScript(chunk), factories, 1)
  registerLoadedJsChunk(chunk)
  return BACKEND.registerChunk(chunk)
}

/**
 * Subscribes to chunk list updates from the update server and applies them.
 */
function registerChunkList(chunkList: DevChunkList) {
  const chunkListScript = getChunkFromRegistration(chunkList.script) as
    | ChunkListPath
    | ChunkListScript
  const chunkListPath = getPathFromScript(chunkListScript)
  // The "chunk" is also registered to finish the loading in the backend
  BACKEND.registerChunk(chunkListPath as string as ChunkPath)
  CHUNK_UPDATE_LISTENERS.push([
    chunkListPath,
    handleApply.bind(null, chunkListPath),
    chunkList.version,
  ])

  // Adding chunks to chunk lists and vice versa.
  chunkListChunksMap.set(chunkListPath, new Set())
  for (const chunk of chunkList.chunks) {
    addChunkToList(chunkListPath, getChunkPath(chunk))
  }

  if (chunkList.source === 'entry') {
    markChunkListAsRuntime(chunkListPath)
  }
}
