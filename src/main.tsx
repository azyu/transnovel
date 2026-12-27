import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import './index.css'
import App from './App.tsx'
import { WebConnection } from './components/WebConnection'
import { isWeb } from './platform/runtime'

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    {isWeb ? <WebConnection><App /></WebConnection> : <App />}
  </StrictMode>,
)
