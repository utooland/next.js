import { getGlobal } from './global.js'
import { helper } from './helper.js'
import { log } from './log.js'

it('preserves exports across a cycle with a conditional require', () => {
  expect(getGlobal()).toBe('global')
  expect(helper()).toBe('helper')
  expect(log()).toBe('globalhelper')
  expect(getGlobal(true)).toBe('globalhelper')
})
