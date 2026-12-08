export function tryit(useLog) {
  if (useLog) return require('./log.js').log()
  return 'global'
}
