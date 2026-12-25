/**
 * E2E tests for the compact service grid and the full screen service modal (task-3767).
 *
 * Every test creates its own fixture service and removes it again.
 */

import { test, expect, type APIRequestContext, type Page } from '@playwright/test'

const REASON = 'Fixture for the service modal e2e run'

/** Creates a fixture service and returns its id with a cleanup function. */
async function createFixture(request: APIRequestContext, name: string, command: string, extra: Record<string, unknown> = {}) {
  const res = await request.post('/api/services', { data: { name, command, port: null, reason: REASON, ...extra } })
  expect(res.ok()).toBeTruthy()
  const { id } = await res.json()
  const cleanup = async () => {
    await request.post(`/api/services/${id}/control`, { data: { action: 'stop' } }).catch(() => {})
    await request.delete(`/api/services/${id}`, { data: { reason: REASON } }).catch(() => {})
  }
  return { id: id as string, cleanup }
}

/** Finds the grid card of a service. */
function cardOf(page: Page, name: string) {
  return page.locator('.service-card', { has: page.locator('h3', { hasText: name }) })
}

const KEEP_RUNNING = `node -e "console.log('modal-token'); setInterval(()=>{},60000);"`

test('a card holds only the power button and the name, and the button follows the status', async ({ page, request }) => {
  const { cleanup } = await createFixture(request, 'E2E-Card', KEEP_RUNNING, { description: 'hidden until opened' })
  try {
    await page.goto('/')
    const card = cardOf(page, 'E2E-Card')
    await expect(card.getByRole('button')).toHaveCount(2)
    await expect(card).toHaveText('E2E-Card')
    await expect(card).toHaveAttribute('data-status', 'stopped')

    await card.getByRole('button', { name: 'Start E2E-Card' }).click()
    await expect(card).toHaveAttribute('data-status', 'running', { timeout: 15000 })
    await expect(page.getByRole('dialog')).toHaveCount(0)

    await card.getByRole('button', { name: 'Stop E2E-Card' }).click()
    await expect(card).toHaveAttribute('data-status', 'stopped', { timeout: 15000 })
  } finally {
    await cleanup()
  }
})

test('a stopped service without a port stays stopped although its log is recent', async ({ page, request }) => {
  const { id, cleanup } = await createFixture(request, 'E2E-StaysOff', KEEP_RUNNING, { noPort: true })
  try {
    await request.post(`/api/services/${id}/control`, { data: { action: 'start' } })
    await request.post(`/api/services/${id}/control`, { data: { action: 'stop' } })
    await page.goto('/')
    // Longer than one reconcile interval, which is where the service used to turn green again.
    await page.waitForTimeout(13000)
    await expect(cardOf(page, 'E2E-StaysOff')).toHaveAttribute('data-status', 'stopped')
  } finally {
    await cleanup()
  }
})

test('the modal shows the terminal, keeps unsaved settings between tabs, and saves them', async ({ page, request }) => {
  const { id, cleanup } = await createFixture(request, 'E2E-Modal', KEEP_RUNNING)
  try {
    await page.goto('/')
    await cardOf(page, 'E2E-Modal').locator('h3').click()
    const dialog = page.getByRole('dialog', { name: 'E2E-Modal' })
    const box = await dialog.boundingBox()
    expect(box).toMatchObject({ x: 0, y: 0, ...page.viewportSize() })

    await dialog.getByRole('button', { name: 'Start E2E-Modal' }).click()
    await expect(dialog.locator('.terminal-output')).toContainText('modal-token', { timeout: 15000 })

    await dialog.getByRole('tab', { name: 'Settings' }).click()
    const description = dialog.getByPlaceholder('Optional')
    await description.fill('typed before switching tabs')
    await dialog.getByRole('tab', { name: 'Terminal' }).click()
    // Two polls of the service list, which must not refill the form.
    await page.waitForTimeout(4500)
    await dialog.getByRole('tab', { name: 'Settings' }).click()
    await expect(description).toHaveValue('typed before switching tabs')

    await dialog.getByPlaceholder(/Raised the context size/).fill('Checking that the settings tab saves')
    await dialog.getByRole('button', { name: 'Save Changes' }).click()
    await expect(dialog).toHaveCount(0)
    expect((await (await request.get(`/api/services/${id}`)).json()).description).toBe('typed before switching tabs')

    await cardOf(page, 'E2E-Modal').locator('h3').click()
    await dialog.getByRole('tab', { name: 'Change log' }).click()
    await expect(dialog.getByText('Checking that the settings tab saves')).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(dialog).toHaveCount(0)
  } finally {
    await cleanup()
  }
})

test('a flag flipped in the modal is not undone by a later settings save', async ({ page, request }) => {
  const { id, cleanup } = await createFixture(request, 'E2E-Flag', KEEP_RUNNING)
  try {
    await page.goto('/')
    await cardOf(page, 'E2E-Flag').locator('h3').click()
    const dialog = page.getByRole('dialog', { name: 'E2E-Flag' })
    await dialog.getByRole('button', { name: 'Auto-restart' }).click()
    await page.getByPlaceholder(/Pinning llama/).fill('Turning on automatic restarts here')
    await page.getByRole('button', { name: 'Apply change' }).click()
    await expect(dialog.getByRole('button', { name: 'Auto-restart' })).toHaveAttribute('aria-pressed', 'true')

    await dialog.getByRole('tab', { name: 'Settings' }).click()
    await dialog.getByPlaceholder(/Raised the context size/).fill('Saving after flipping the flag')
    await dialog.getByRole('button', { name: 'Save Changes' }).click()
    await expect(dialog).toHaveCount(0)
    expect((await (await request.get(`/api/services/${id}`)).json()).autoRestart).toBe(true)
  } finally {
    await cleanup()
  }
})

test('a refused start is shown on the page', async ({ page, request }) => {
  const { cleanup } = await createFixture(request, 'E2E-Refused', KEEP_RUNNING)
  try {
    await page.route('**/control', route => route.fulfill({ status: 409, json: { error: 'GPU 1 has 1796 MB free' } }))
    await page.goto('/')
    await cardOf(page, 'E2E-Refused').getByRole('button', { name: 'Start E2E-Refused' }).click()
    await expect(page.getByRole('alert').filter({ hasText: 'Could not start E2E-Refused: GPU 1 has 1796 MB free' })).toBeVisible()
  } finally {
    await cleanup()
  }
})

test('dragging a card reorders the grid without opening the modal', async ({ page, request }) => {
  const first = await createFixture(request, 'E2E-DragA', KEEP_RUNNING)
  const second = await createFixture(request, 'E2E-DragB', KEEP_RUNNING)
  try {
    await page.goto('/')
    const names = () => page.locator('.service-card h3').allTextContents()
    await expect(cardOf(page, 'E2E-DragB')).toBeVisible()
    const from = (await cardOf(page, 'E2E-DragB').locator('h3').boundingBox())!
    const to = (await cardOf(page, 'E2E-DragA').locator('h3').boundingBox())!
    await page.mouse.move(from.x + 5, from.y + 5)
    await page.mouse.down()
    await page.mouse.move(to.x + 5, to.y + 5, { steps: 10 })
    await page.mouse.up()
    await expect.poll(async () => { const all = await names(); return all.indexOf('E2E-DragB') < all.indexOf('E2E-DragA') }).toBe(true)
    await expect(page.getByRole('dialog')).toHaveCount(0)
  } finally {
    await first.cleanup()
    await second.cleanup()
  }
})
