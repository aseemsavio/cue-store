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

    const pageStamp = `pgtok${Date.now()}${Math.floor(Math.random() * 100000)}`
    const pagingRes = await page.request.post('/v1/memories/batch', {
      data: {
        memories: Array.from({ length: 11 }, (_, i) => ({
          kind: 'note',
          text: `e2e paging ${pageStamp} item ${i}`,
          source: 'e2e',
        })),
      },
      headers: mutationHeaders,
    })
    expect(pagingRes.status()).toBe(201)
    const pagingIds = ((await pagingRes.json()).memories as Array<{ id: string }>).map((m) => m.id)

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

    await test.step('search landing is the default view and stays quiet until queried', async () => {
      await page.goto('/')
      await expect(page).toHaveTitle('Search · Cue Store')
      await expect(page.getByRole('link', { name: 'Cue Store' })).toBeVisible()
      await expect(page.locator('.topnav')).toHaveCount(0)
      await expect(page.locator('.bottomnav')).toHaveCount(0)
      await expect(page.locator('.topbar').getByRole('button', { name: 'Users' })).toHaveCount(0)
      const searchbox = page.getByRole('searchbox', { name: /search/i })
      await expect(searchbox).toBeVisible()
      await expect(searchbox).toHaveValue('')
      await expect(page.locator('.result-card')).toHaveCount(0)
      await expect(page.locator('.search-empty')).toHaveCount(0)
      await expect(page.getByRole('button', { name: 'Search', exact: true })).toBeDisabled()
    })

    await test.step('theme toggle switches light and dark', async () => {
      const toggle = page.getByRole('switch', { name: 'Toggle light mode' })
      await expect(toggle).toBeVisible()
      await toggle.click()
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'light')
      await toggle.click()
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')
    })

    await test.step('user menu opens storage metrics and navigation returns to search', async () => {
      await page.getByRole('button', { name: 'Account menu' }).click()
      await page.locator('.menu').getByRole('button', { name: 'Storage' }).click()
      await page.waitForURL(/\/storage$/)
      await expect(page).toHaveTitle('Storage · Cue Store')
      await expect(page.locator('.metric-card')).toHaveCount(6)
      await expect(page.locator('[data-metric="memories"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="relations"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="vectors"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="documents"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="chunks"] .metric-value')).toHaveText(/[1-9]/)
      await expect(page.locator('[data-metric="relations"]')).toContainText('Knowledge graph')
      await expect(page.locator('.metric-note')).toHaveCount(0)
      await expect(page.locator('.kind-grid')).toContainText('Facts')

      await page.getByRole('link', { name: 'Cue Store' }).click()
      await page.waitForURL((url) => url.pathname === '/' && url.search === '')
      await expect(page).toHaveTitle('Search · Cue Store')
      const searchbox = page.getByRole('searchbox', { name: /search/i })
      await expect(searchbox).toBeVisible()

      await page.getByRole('button', { name: 'Account menu' }).click()
      await page.locator('.menu').getByRole('button', { name: 'Storage' }).click()
      await page.waitForURL(/\/storage$/)
      await page.keyboard.press('/')
      await page.waitForURL((url) => url.pathname === '/')
      await expect(searchbox).toBeFocused()

    })

    await test.step('search shows memories, documents and graph results', async () => {
      const searchbox = page.getByRole('searchbox', { name: /search/i })
      await expect(searchbox).toBeVisible()
      await expect(searchbox).toBeFocused()
      await expect(page.locator('.result-card')).toHaveCount(0)
      await expect(page.locator('.search-empty')).toHaveCount(0)

      await searchbox.fill(String(stamp))
      await page.waitForTimeout(400)
      await expect(page.locator('.result-card')).toHaveCount(0)
      await page.getByRole('button', { name: 'Search', exact: true }).click()
      await page.waitForURL((url) => url.pathname === '/' && url.searchParams.get('q') === String(stamp))
      await expect(page.locator('.result-card.memory-card', { hasText: marker })).toBeVisible()
      await expect(page.locator('.result-card.chunk-card', { hasText: docTitle })).toBeVisible()
      await expect(page.locator('.graph-view')).toContainText(marker)

      await page.reload()
      await expect(searchbox).toHaveValue(String(stamp))
      await expect(page.locator('.result-card.memory-card', { hasText: marker })).toBeVisible()
    })

    await test.step('search pagination and query are deep-linkable from the URL', async () => {
      const searchbox = page.getByRole('searchbox', { name: /search/i })
      await page.goto('/')
      await searchbox.fill(pageStamp)
      await searchbox.press('Enter')
      await page.waitForURL((url) => url.pathname === '/' && url.searchParams.get('q') === pageStamp)
      await expect(page.locator('.result-card.memory-card')).toHaveCount(10)
      await page.getByRole('button', { name: /Next/i }).click()
      await page.waitForURL(/[?&]page=2/)
      await expect(page.locator('.pager-page')).toHaveText('Page 2')
      await expect(page.locator('.result-card.memory-card')).toHaveCount(1)

      await page.reload()
      await expect(page.locator('.pager-page')).toHaveText('Page 2')
      await expect(searchbox).toHaveValue(pageStamp)
      await expect(page.locator('.result-card.memory-card')).toHaveCount(1)

      await page.getByRole('button', { name: /Previous/i }).click()
      await page.waitForURL((url) => !url.search.includes('page='))
      await expect(page.locator('.pager-page')).toHaveText('Page 1')
      await expect(page.locator('.result-card.memory-card')).toHaveCount(10)

      await page.getByRole('link', { name: 'Cue Store' }).click()
      await page.waitForURL((url) => url.pathname === '/' && url.search === '')
      await expect(searchbox).toHaveValue('')
      await expect(page.locator('.result-card')).toHaveCount(0)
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
        await expect(page.locator('.searchbar')).toBeVisible()
        await banner.getByRole('button', { name: 'Exit' }).click()
        await expect(page.locator('.impbanner')).toHaveCount(0)
      }
    })

    await test.step('session refreshes when access cookie is dropped', async () => {
      await page.context().clearCookies({ name: 'cue_store_access' })
      await page.reload()
      await expect(page.locator('.topbar')).toBeVisible()
    })

    await page.request.post('/v1/memories/batch-delete', {
      data: { ids: pagingIds },
      headers: mutationHeaders,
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

  test('spaces selector creates, scopes, edits and deletes spaces', async ({ page }) => {
    const stamp = Date.now()
    const spaceName = `E2E Space ${stamp}`
    const editedName = `E2E Space ${stamp} Edited`
    const defaultMarker = `e2edefault${stamp}`
    const spaceMarker = `e2espace${stamp}`

    await page.goto('/')
    const trigger = page.getByRole('button', { name: 'Switch space' })
    await expect(trigger).toBeVisible()
    await expect(page.locator('.space-trigger-label')).toHaveText('Global')

    await trigger.click()
    await expect(page.locator('.space-menu')).toBeVisible()
    const globalRow = page.locator('.space-row', { hasText: 'Global' })
    await expect(globalRow).toHaveAttribute('aria-checked', 'true')
    const defaultItem = page.locator('.space-item', { hasText: 'Default' })
    await expect(defaultItem).toBeVisible()
    await expect(defaultItem.getByRole('button', { name: /Edit|Delete/ })).toHaveCount(0)

    await page.getByRole('button', { name: 'New space' }).click()
    await page.getByLabel('New space name').fill(spaceName)
    await page.getByLabel('New space description').fill('Created from the E2E space selector')
    await page.getByRole('button', { name: 'Create', exact: true }).click()
    await expect(page.locator('.space-menu')).toHaveCount(0)
    await expect(page.locator('.space-trigger-label')).toHaveText(spaceName)

    const mutationHeaders = {
      'Content-Type': 'application/json',
      Origin: new URL(page.url()).origin,
    }
    const spacesRes = await page.request.get('/v1/spaces')
    const spacesBody = (await spacesRes.json()) as { spaces: Array<{ id: string; name: string }> }
    const createdSpace = spacesBody.spaces.find((s) => s.name === spaceName)
    expect(createdSpace).toBeTruthy()
    const spaceId = createdSpace!.id

    const defaultMemRes = await page.request.post('/v1/memories', {
      data: { kind: 'note', text: `default scope marker ${defaultMarker}`, source: 'e2e-space' },
      headers: mutationHeaders,
    })
    expect(defaultMemRes.status()).toBe(201)
    const defaultMemId = ((await defaultMemRes.json()) as { id: string }).id
    const spaceMemRes = await page.request.post('/v1/memories', {
      data: {
        kind: 'note',
        text: `space scope marker ${spaceMarker}`,
        source: 'e2e-space',
        space_id: spaceId,
      },
      headers: mutationHeaders,
    })
    expect(spaceMemRes.status()).toBe(201)
    const spaceMemId = ((await spaceMemRes.json()) as { id: string }).id

    await page.goto('/')
    const searchbox = page.getByRole('searchbox', { name: /search/i })
    await expect(searchbox).toHaveAttribute('placeholder', `Search in ${spaceName}`)
    await searchbox.fill(spaceMarker)
    await searchbox.press('Enter')
    await expect(page.locator('.result-card.memory-card', { hasText: spaceMarker })).toBeVisible()

    await page.goto('/')
    await page.getByRole('searchbox', { name: /search/i }).fill(defaultMarker)
    await page.getByRole('searchbox', { name: /search/i }).press('Enter')
    await expect(page.locator('.result-card.memory-card', { hasText: defaultMarker })).toHaveCount(0)

    await page.goto('/storage')
    await expect(page.locator('[data-metric="memories"] .metric-value')).toHaveText('1')

    await page.goto('/')
    await trigger.click()
    await page.locator('.space-row', { hasText: 'Global' }).click()
    await expect(page.locator('.space-trigger-label')).toHaveText('Global')
    await expect(page.getByRole('searchbox', { name: /search/i })).toHaveAttribute('placeholder', 'Search all spaces')

    await page.getByRole('searchbox', { name: /search/i }).fill(defaultMarker)
    await page.getByRole('searchbox', { name: /search/i }).press('Enter')
    await expect(page.locator('.result-card.memory-card', { hasText: defaultMarker })).toBeVisible()

    await page.goto('/')
    await trigger.click()
    await page.locator('.space-item', { hasText: spaceName }).locator('.space-row').click()
    await expect(page.locator('.space-trigger-label')).toHaveText(spaceName)

    await trigger.click()
    const editItem = page.locator('.space-item', { hasText: spaceName })
    await editItem.hover()
    await editItem.getByRole('button', { name: `Edit ${spaceName}` }).click()
    await page.getByLabel('Space name').fill(editedName)
    await page.getByRole('button', { name: 'Save', exact: true }).click()
    await expect(page.locator('.space-row', { hasText: editedName })).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(page.locator('.space-trigger-label')).toHaveText(editedName)

    await trigger.click()
    const deleteItem = page.locator('.space-item', { hasText: editedName })
    await deleteItem.hover()
    await deleteItem.getByRole('button', { name: `Delete ${editedName}` }).click()
    const dialog = page.locator('.space-dialog')
    await expect(dialog).toBeVisible()
    await expect(dialog).toHaveAttribute('role', 'alertdialog')
    await expect(dialog).toContainText(`Delete ${editedName}?`)
    await dialog.getByRole('button', { name: 'Delete space', exact: true }).click()
    await expect(dialog).toHaveCount(0)
    await expect(page.locator('.space-trigger-label')).toHaveText('Global')
    await page.keyboard.press('Escape')

    const goneRes = await page.request.get(`/v1/memories/${spaceMemId}`)
    expect(goneRes.status()).toBe(404)
    await page.request.delete(`/v1/memories/${defaultMemId}`, { headers: mutationHeaders })
  })
})
