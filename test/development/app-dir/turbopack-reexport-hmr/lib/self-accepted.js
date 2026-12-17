export { value } from './source'

export function read() {
  return 'local-v1'
}

if (import.meta.turbopackHot) {
  import.meta.turbopackHot.accept()
}
