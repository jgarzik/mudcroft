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

test('changing the password in the game keeps you playing', async ({ page }) => {
  await register(page, uniqueName('newpw'))
  await enterWorld(page)
  await page.getByRole('button', { name: 'Password' }).click()
  const dialog = page.getByTestId('password-dialog')
  await dialog.getByLabel('Current password').fill(PASSWORD)
  await dialog.getByLabel('New password', { exact: true }).fill('another-pass')
  await dialog.getByLabel('New password again').fill('another-pass')
  await dialog.getByRole('button', { name: 'Change password' }).click()
  await expect(dialog).toBeHidden()

  await expect(page.getByTestId('connection-status')).toHaveText('connected')
  await command(page, 'say still here')
  await expect(terminal(page)).toContainText('You say: still here')
})
