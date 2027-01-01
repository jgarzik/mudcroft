import type { Page } from '@playwright/test'
import { test, expect, command, enterWorld, register, terminal, uniqueName, PASSWORD } from './fixtures'

test('register, log out and log back in', async ({ page }) => {
  const name = uniqueName('auth')
  await register(page, name)

  // Logging out from the picker returns to the auth screen
  await page.getByRole('button', { name: 'Logout' }).click()
  await expect(page.getByTestId('auth-username')).toBeVisible()

  await page.getByTestId('auth-username').fill(name)
  await page.getByTestId('auth-password').fill(PASSWORD)
  await page.getByTestId('auth-submit').click()
  await expect(page.getByTestId('universe-list')).toBeVisible()
  await expect(page.getByTestId('universe-item').filter({ hasText: 'E2E World' })).toBeVisible()
})

test('wrong password is rejected', async ({ page }) => {
  const name = uniqueName('badpw')
  await register(page, name)
  await page.getByRole('button', { name: 'Logout' }).click()

  await page.getByTestId('auth-username').fill(name)
  await page.getByTestId('auth-password').fill('not-the-password')
  await page.getByTestId('auth-submit').click()
  await expect(page.getByTestId('auth-error')).toBeVisible()
  await expect(page.getByTestId('universe-list')).toHaveCount(0)
})

test('session survives a page reload', async ({ page }) => {
  await register(page, uniqueName('reload'))
  await page.reload()
  await expect(page.getByTestId('universe-list')).toBeVisible()
})

async function changePassword(page: Page) {
  await page.getByRole('button', { name: 'Password' }).click()
  const dialog = page.getByTestId('password-dialog')
  await dialog.getByLabel('Current password').fill(PASSWORD)
  await dialog.getByLabel('New password', { exact: true }).fill('another-pass')
  await dialog.getByLabel('New password again').fill('another-pass')
  await dialog.getByRole('button', { name: 'Change password' }).click()
  return dialog
}

/** Longer than the client waits before it reconnects */
const RECONNECT_MS = 2500

/** How many game connections the page opens from now on */
function countConnections(page: Page) {
  const opened: string[] = []
  page.on('websocket', (ws) => opened.push(ws.url()))
  return opened
}

test('changing the password in the game keeps you playing', async ({ page }) => {
  await register(page, uniqueName('newpw'))
  await enterWorld(page)
  const opened = countConnections(page)
  await expect(await changePassword(page)).toBeHidden()

  await expect(page.getByTestId('connection-status')).toHaveText('connected')
  await command(page, 'say still here')
  await expect(terminal(page)).toContainText('You say: still here')

  // The old connection does not come back to disturb the new one
  await page.waitForTimeout(RECONNECT_MS)
  expect(opened).toHaveLength(1)
  await expect(page.getByTestId('connection-status')).toHaveText('connected')
})

test('leaving a world ends its connection', async ({ page }) => {
  await register(page, uniqueName('leaver'))
  await enterWorld(page)
  const opened = countConnections(page)
  await page.getByRole('button', { name: 'Worlds' }).click()
  await expect(page.getByTestId('universe-item').first()).toBeVisible()
  await page.waitForTimeout(RECONNECT_MS)
  expect(opened).toHaveLength(0)
})

test('logging out during a password change stays logged out', async ({ page }) => {
  await register(page, uniqueName('hasty'))
  await enterWorld(page)
  await page.route('**/auth/password', async (route) => {
    const reply = await route.fetch()
    await new Promise((done) => setTimeout(done, 1000))
    await route.fulfill({ response: reply })
  })
  const answered = page.waitForResponse('**/auth/password')
  const dialog = await changePassword(page)
  await dialog.getByRole('button', { name: 'Close' }).click()
  await page.getByTestId('logout').click()
  await (await answered).finished()
  await page.waitForTimeout(200)
  await expect(page.getByTestId('auth-username')).toBeVisible()
  expect(await page.evaluate(() => JSON.stringify(localStorage))).not.toMatch(/"token\\?":\\?"[0-9a-f]{64}/)
})
