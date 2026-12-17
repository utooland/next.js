'use client'

import { useRef, useState } from 'react'
import { value } from '../lib/forwarder'
import { namespace } from '../lib/namespace-lib'

export default function Page() {
  const first = useRef<typeof import('../lib/self-accepted') | null>(null)
  const [local, setLocal] = useState('')

  async function reimport() {
    const namespace = await import('../lib/self-accepted')
    first.current ??= namespace
    setLocal(
      [first.current.read(), namespace.read(), namespace.value].join(' ')
    )
  }

  return (
    <main>
      <p id="forwarded">{value}</p>
      <p id="namespace">{namespace.member}</p>
      <button id="reimport" onClick={reimport}>
        {local || 'Import'}
      </button>
    </main>
  )
}
