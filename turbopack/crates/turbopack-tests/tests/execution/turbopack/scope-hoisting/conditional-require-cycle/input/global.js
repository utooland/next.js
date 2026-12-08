import { tryit } from './tryit.js'

export function getGlobal(useLog = false) {
  return tryit(useLog)
}
