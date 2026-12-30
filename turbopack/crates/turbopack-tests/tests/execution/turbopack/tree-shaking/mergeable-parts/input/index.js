import { getValue, increment, setValue } from './state.js'
import { readCycle } from './cycle-a.js'
import { firstValue } from './first.js'
import { secondValue } from './second.js'
import { order } from './order.js'
import './order-entry.js'
import {
  value as forwardedValue,
  setValue as forwardedSetValue,
} from './barrel.js'
import * as stateNamespace from './barrel.js'
import { staticValue, dynamicValue } from './dynamic-reexport.js'
import * as dynamicNamespace from './dynamic-reexport.js'
import { count, readCount, setCountWithEval } from './mutable-eval.js'
import { readSharedWithEval, updateShared } from './mutable-reexport-eval.js'
import { live } from 'side-effect-free-pkg/live.js'
import { dead } from 'side-effect-free-pkg/dead.js'

it('preserves live bindings across merged parts', () => {
  expect(Array.from(__turbopack_modules__.keys())).not.toContainEqual(
    expect.stringMatching(/mergeable-parts\/input\/state\.js.*internal part/)
  )
  expect(getValue()).toBe(0)
  increment()
  expect(getValue()).toBe(1)
  setValue(42)
  expect(getValue()).toBe(42)
  expect(forwardedValue).toBe(42)
  forwardedSetValue(7)
  expect(forwardedValue).toBe(7)
  expect(stateNamespace.value).toBe(7)
  expect(Object.getOwnPropertyDescriptor(stateNamespace, 'value').set).toBe(
    undefined
  )
  expect(getValue()).toBe(7)
})

it('keeps syntax contexts separate', () => {
  expect(firstValue()).toBe('first')
  expect(secondValue()).toBe('second')
})

it('preserves cycles and evaluation order', () => {
  expect(readCycle()).toBe('ab')
  expect(order).toEqual(['dependency', 'entry'])
})

it('merges fragments with dynamic CJS reexports', () => {
  // Utoo registers the namespace fallback as an alias of the entry factory.
  // No fragment may introduce its own factory.
  const factories = Array.from(__turbopack_modules__.entries())
  const entry = factories.find(([id]) =>
    id.endsWith('mergeable-parts/input/index.js [test] (ecmascript)')
  )
  expect(entry).toBeDefined()
  for (const [id, factory] of factories) {
    if (
      /mergeable-parts\/input\/dynamic-reexport\.js \[test\] \(ecmascript\) <(exports|facade|internal part \d+)>$/.test(id)
    ) {
      expect(factory).toBe(entry[1])
    }
  }
  expect(staticValue).toBe('from-esm')
  expect(dynamicValue).toBe('from-cjs')
  expect(dynamicNamespace.staticValue).toBe('from-esm')
  expect(dynamicNamespace.dynamicValue).toBe('from-cjs')
  expect(Object.keys(dynamicNamespace).sort()).toEqual([
    'dynamicValue',
    'staticValue',
    'unusedDynamic',
  ])
})

it('preserves mutable bindings across merged and unmerged fragments', () => {
  expect(count).toBe(0)
  expect(readCount()).toBe(0)
  expect(setCountWithEval(9)).toBe(9)
  expect(count).toBe(9)
  expect(readCount()).toBe(9)
  expect(readSharedWithEval()).toBe(30)
  expect(updateShared(15)).toBe(35)
  expect(readSharedWithEval()).toBe(35)
})

it('drops unused side-effect-free imports eliminated by constant folding', () => {
  expect(Array.from(__turbopack_modules__.keys())).not.toContainEqual(
    expect.stringMatching(/side-effect-free-pkg\/dead\.js/)
  )
  if (true) {
    expect(live()).toBe('live')
    return
  }
  dead()
})
