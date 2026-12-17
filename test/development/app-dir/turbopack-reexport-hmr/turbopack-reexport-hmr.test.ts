import { nextTestSetup } from 'e2e-utils'
import { retry } from 'next-test-utils'

const forwardedV2 = `
export const value = 'forwarded-v2'
export const replacement = 'replacement-v2'
`

const namespaceV2 = `
export const member = 'namespace-v2'
export const replacement = 'namespace-replacement-v2'
`

describe('Turbopack re-export HMR', () => {
  const { next, isTurbopack } = nextTestSetup({
    files: __dirname,
  })

  if (isTurbopack) {
    it('re-imports updated local bindings from a self-accepted module with re-exports', async () => {
      const browser = await next.browser('/')
      const read = async (expected: string) => {
        await retry(async () => {
          await browser.elementByCss('#reimport').click()
          expect(await browser.elementByCss('#reimport').text()).toBe(
            `${expected} ${expected} forwarded-v1`
          )
        })
      }

      await read('local-v1')
      await browser.eval('window.beforeReimport = true')
      await next.patchFile('lib/self-accepted.js', (source) =>
        source.replace('local-v1', 'local-v2')
      )
      await read('local-v2')
      await next.patchFile('lib/self-accepted.js', (source) =>
        source.replace('local-v2', 'local-v1')
      )
      await read('local-v1')
      expect(await browser.eval('window.beforeReimport')).toBe(true)
    })
  }

  it('updates forwarded exports and namespace members without stale values', async () => {
    const browser = await next.browser('/')

    expect(await browser.elementByCss('#forwarded').text()).toBe('forwarded-v1')
    expect(await browser.elementByCss('#namespace').text()).toBe('namespace-v1')

    await next.patchFile('lib/source.js', forwardedV2)
    await retry(async () => {
      expect(await browser.elementByCss('#forwarded').text()).toBe(
        'forwarded-v2'
      )
    })

    await next.patchFile('lib/namespace-source.js', namespaceV2)
    await retry(async () => {
      expect(await browser.elementByCss('#namespace').text()).toBe(
        'namespace-v2'
      )
    })

    expect(await browser.elementByCss('#forwarded').text()).not.toContain(
      'stale'
    )
    expect(await browser.elementByCss('#namespace').text()).not.toContain(
      'stale'
    )
  })
})
