// First: it configures zod before the modules with schemas run.
import '@/lib/zod-config'

import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'

import { App } from '@/App'
import '@/styles.css'

const container = document.getElementById('root')

if (!container) {
  throw new Error('Root container not found.')
}

createRoot(container).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
