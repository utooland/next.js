import { getGlobal } from './global.js'
import { helper } from './helper.js'

export function log() {
  return getGlobal() + helper()
}
