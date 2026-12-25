import { test } from '@playwright/test'

test('snapshot of UI state', async ({ page }) => {
  await page.goto('/')
  await page.waitForSelector('h3', { timeout: 15000 })

  const cards = await page.locator('.card').all()
  for (const card of cards) {
    const name = (await card.locator('h3').first().textContent())?.trim()
    console.log(`[CARD] ${name} | ${await card.getAttribute('data-status')}`)
  }
  await page.screenshot({ path: 'e2e-diagnose-state.png', fullPage: true })
})
