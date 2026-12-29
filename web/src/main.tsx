import React from 'react'
import ReactDOM from 'react-dom/client'
import { BrowserRouter } from 'react-router-dom'
import App from './App'
import './theme.css'
import './app.css'

let storedTheme = 'dark'
try {
  const saved = localStorage.getItem('cue_store_theme')
  if (saved === 'light' || saved === 'dark') storedTheme = saved
} catch {
  // Keep the default theme when storage is unavailable.
}
document.documentElement.dataset.theme = storedTheme
document.querySelector('meta[name="color-scheme"]')?.setAttribute('content', storedTheme)

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <BrowserRouter>
      <App />
    </BrowserRouter>
  </React.StrictMode>,
)
