import { test, expect, type Page } from '@playwright/test'

const E2E_EMAIL = process.env.E2E_EMAIL || ''
const E2E_PASSWORD = process.env.E2E_PASSWORD || ''

async function signInThroughOidc(page: Page) {
  await page.goto('/auth/login', { timeout: 20_000 })
  await page.locator('input[name="loginName"]').waitFor({ timeout: 15_000 })
  await page.fill('input[name="loginName"]', E2E_EMAIL)
  await page.getByRole('button', { name: /next/i }).click()
  await page.locator('input[type="password"]').first().waitFor({ timeout: 10_000 })
  await page.locator('input[type="password"]').first().fill(E2E_PASSWORD)
  await page.getByRole('button', { name: /next/i }).click()
  await page.waitForTimeout(1200)
  const body = await page.locator('body').innerText().catch(() => '')
  if (body.includes('Skip') && (await page.getByRole('button', { name: /skip/i }).count()) > 0) {
    await page.getByRole('button', { name: /skip/i }).click().catch(() => {})
  }
  await page.waitForURL((url) => !url.pathname.startsWith('/ui/') && !url.pathname.startsWith('/oauth/') && !url.pathname.startsWith('/auth/'), {
    timeout: 20_000,
  })
  await page.locator('.topbar').waitFor({ timeout: 15_000 })
}

test.describe('Cue Store web UI', () => {
  test('storage dashboard, admin and session', async ({ page }) => {
    const stamp = Date.now()
    const marker = `e2e memory ${stamp}`
    const docTitle = `e2e runbook ${stamp}`

    if (E2E_EMAIL && E2E_PASSWORD) {
      await signInThroughOidc(page)
    }

    const mutationHeaders = {
      'Content-Type': 'application/json',
      Origin: new URL(page.url()).origin,
    }
    const memRes = await page.request.post('/v1/memories', {
      data: {
        kind: 'fact',
        text: marker,
        source: 'e2e',
      },
      headers: mutationHeaders,
    })
    expect(memRes.status()).toBe(201)
    const memId = (await memRes.json()).id as string

    const relRes = await page.request.post('/v1/graph/relations', {
      data: {
        subject: 'cue',
        predicate: 'likes',
        object: marker,
        source: 'e2e',
      },
      headers: mutationHeaders,
    })
    expect(relRes.status()).toBe(201)
    const relId = (await relRes.json()).id as string

    const docRes = await page.request.post('/v1/documents', {
      data: {
        title: docTitle,
        mime: 'text/markdown',
        content: '# Alpha\n\nFirst version alpha body.\n\n## Beta\n\nFirst version beta body.',
      },
      headers: mutationHeaders,
    })
    expect(docRes.status()).toBe(201)
    const docId = (await docRes.json()).id as string

    const v2Res = await page.request.post(`/v1/documents/${docId}/versions`, {
      data: { content: '# Alpha\n\nSecond version alpha body only.' },
      headers: mutationHeaders,
    })
    expect(v2Res.status()).toBe(201)

    await test.step('dashboard shows storage metrics only', async () => {
      await page.goto('/')
      await expect(page).toHaveTitle('Cue Store')
      await expect(page.getByRole('link', { name: 'Cue Store' })).toBeVisible()
      await expect(page.locator('.topnav').getByRole('button', { name: 'Search' })).toHaveCount(0)
      await expect(page.locator('.topnav').getByRole('button', { name: 'Documents' })).toHaveCount(0)
      await expect(page.locator('.topbar').getByRole('button', { name: 'Users' })).toHaveCount(0)
      await expect(page.locator('.metric-card')).toHaveCount(6)
      await expect(page.locator('[data-metric="memories"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="relations"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="vectors"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="documents"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="chunks"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('.kind-grid')).toContainText('Facts')
    })

    await test.step('theme toggle switches light and dark', async () => {
      const toggle = page.getByRole('switch', { name: 'Toggle light mode' })
      await expect(toggle).toBeVisible()
      await toggle.click()
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'light')
      await toggle.click()
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')
    })

    await test.step('admin users list and impersonation banner', async () => {
      await page.getByRole('button', { name: 'Account menu' }).click()
      await page.locator('.menu').getByRole('button', { name: 'Users' }).click()
      await expect(page.getByRole('heading', { name: 'Users' })).toBeVisible()
      const rows = page.locator('.user-row')
      await expect(rows.first()).toBeVisible()
      const targetRow = page.locator('.user-row', { hasText: 'user@homelab.local' }).first()
      const rowToUse = (await targetRow.count()) > 0 ? targetRow : rows.first()
      const impersonateButton = rowToUse.getByRole('button', { name: 'Impersonate' })
      if ((await impersonateButton.count()) > 0) {
        await impersonateButton.click()
        const banner = page.locator('.impbanner')
        await expect(banner).toBeVisible()
        await expect(page.locator('.metric-card').first()).toBeVisible()
        await banner.getByRole('button', { name: 'Exit' }).click()
        await expect(page.locator('.impbanner')).toHaveCount(0)
      }
    })

    await test.step('session refreshes when access cookie is dropped', async () => {
      await page.context().clearCookies({ name: 'cue_store_access' })
      await page.reload()
      await expect(page.locator('.topbar')).toBeVisible()
    })

    await page.request.delete(`/v1/memories/${memId}`, { headers: mutationHeaders })
    await page.request.delete(`/v1/graph/relations/${relId}`, { headers: mutationHeaders })
    await page.request.delete(`/v1/documents/${docId}`, { headers: mutationHeaders })

    await test.step('account menu signs out', async () => {
      await page.getByRole('button', { name: 'Account menu' }).click()
      await expect(page.locator('.menu')).toBeVisible()
      await page.locator('.menu').getByRole('button', { name: 'Sign out' }).click()
      await expect(page.getByRole('link', { name: 'Sign in with SSO' })).toBeVisible()
    })
  })
})
