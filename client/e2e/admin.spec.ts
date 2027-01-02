import type { Browser, Page } from '@playwright/test'
import { test, expect, login, register, submitLogin, terminal, PASSWORD } from './fixtures'
import { ADMIN, startServer, stopServer, type ServerState } from './server'

// A server of its own, as a fresh install leaves it: no world yet, and its
// settings can change without disturbing other tests
let server: ServerState
test.describe.configure({ mode: 'serial' })
test.beforeAll(async () => {
  server = await startServer({}, { empty: true })
})
test.afterAll(() => stopServer(server))

/** A page of its own on that server */
async function open(browser: Browser): Promise<Page> {
  const context = await browser.newContext({ baseURL: server.url })
  await context.route(/fonts\.(googleapis|gstatic)\.com/, (route) => route.abort())
  return context.newPage()
}

async function asAdmin(browser: Browser): Promise<Page> {
  const page = await open(browser)
  await login(page, ADMIN.username, ADMIN.password)
  return page
}

async function enter(page: Page, world: string) {
  await page.getByTestId('universe-item').filter({ hasText: world }).dblclick()
  await expect(page.getByTestId('connection-status')).toHaveText('connected')
}

test('the first admin creates a world and plays in it', async ({ browser }) => {
  const page = await asAdmin(browser)
  await expect(page.getByTestId('no-universes')).toBeVisible()

  await page.getByRole('button', { name: 'Create world' }).click()
  const dialog = page.getByTestId('create-world-dialog')
  await dialog.getByLabel('Name').fill('My First World!')
  await expect(dialog.getByLabel('Id')).toHaveValue('my-first-world')
  await dialog.getByRole('button', { name: 'Create world' }).click()

  await expect(dialog).toBeHidden()
  await page.getByTestId('enter-world').click()
  await expect(page.getByTestId('room-name')).toHaveText('Cave Entrance')

  // And back to the list
  await page.getByRole('button', { name: 'Worlds' }).click()
  await expect(page.getByTestId('universe-item')).toHaveCount(1)
})

test('players see no admin tools', async ({ browser }) => {
  const page = await open(browser)
  await register(page, 'plain_player')
  await expect(page.getByTestId('universe-item')).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Change password' })).toBeVisible()
  for (const name of ['Create world', 'Server', 'Manage My First World!']) {
    await expect(page.getByRole('button', { name })).toHaveCount(0)
  }
})

test('kick and ban from a world', async ({ browser }) => {
  const player = await open(browser)
  await register(player, 'rude_player')
  await enter(player, 'My First World!')

  const admin = await asAdmin(browser)
  await admin.getByRole('button', { name: 'Manage My First World!' }).click()
  const playing = admin.getByTestId('world-players').getByTestId('admin-row').filter({ hasText: 'rude_player' })
  await playing.getByRole('button', { name: 'Kick' }).click()
  await playing.getByLabel('Reason').fill('cool off')
  await playing.getByRole('button', { name: 'Kick now' }).click()
  await expect(terminal(player)).toContainText('cool off')
  await expect(playing).toHaveCount(0)

  // Kicked, they may come back; banned, they may not
  await player.getByRole('button', { name: 'Worlds' }).click()
  await enter(player, 'My First World!')
  await expect(player.getByTestId('room-name')).toBeVisible()
  await admin.getByRole('button', { name: 'Close' }).click()
  await admin.getByRole('button', { name: 'Manage My First World!' }).click()
  await playing.getByRole('button', { name: 'Ban' }).click()
  await playing.getByLabel('Reason').fill('spam')
  await playing.getByRole('button', { name: 'Ban now' }).click()
  const banned = admin.getByTestId('world-bans').getByTestId('admin-row')
  await expect(banned).toContainText('rude_player')
  await player.getByRole('button', { name: 'Worlds' }).click()
  await player.getByTestId('universe-item').dblclick()
  await expect(terminal(player)).toContainText('You are banned from this world: spam')

  await banned.getByRole('button', { name: 'Lift ban' }).click()
  await expect(banned).toHaveCount(0)
})

test('accounts: reset a password, ban from the server', async ({ browser }) => {
  const player = await open(browser)
  await register(player, 'lost_player')
  const admin = await asAdmin(browser)
  await admin.getByRole('button', { name: 'Server' }).click()
  await admin.getByLabel('Find an account').fill('LOST')
  const row = admin.getByTestId('admin-row')
  await expect(row).toHaveCount(1)

  await row.getByRole('button', { name: 'Reset password' }).click()
  await row.getByLabel('New password').fill('found-again')
  await row.getByRole('button', { name: 'Reset password now' }).click()
  await expect(row.getByLabel('New password')).toHaveCount(0)
  // Their old login is over, and the page says so
  await player.reload()
  await expect(player.getByText('Your login has ended')).toBeVisible()
  await submitLogin(player, 'lost_player', 'found-again')
  await expect(player.getByTestId('universe-list')).toBeVisible()

  await row.getByRole('button', { name: 'Ban', exact: true }).click()
  await row.getByLabel('Reason').fill('cheating')
  await row.getByRole('button', { name: 'Ban now' }).click()
  await expect(row).toContainText('banned: cheating')
  await player.reload()
  await submitLogin(player, 'lost_player', 'found-again')
  await expect(player.getByTestId('auth-error')).toContainText('cheating')

  // An admin's refusal shows up where it was asked
  await admin.getByLabel('Find an account').fill(ADMIN.username)
  await expect(row).toContainText(ADMIN.username)
  await row.getByRole('button', { name: 'Ban', exact: true }).click()
  await row.getByRole('button', { name: 'Ban now' }).click()
  await expect(row.getByRole('alert')).toContainText('lower access level')
})

test('closed registration leaves only the login', async ({ browser }) => {
  const admin = await asAdmin(browser)
  await admin.getByRole('button', { name: 'Server' }).click()
  const open_ = admin.getByLabel('Anyone can create an account')
  await expect(open_).toBeChecked()
  await open_.click()
  await expect(open_).not.toBeChecked()

  const visitor = await open(browser)
  await visitor.goto('/')
  await expect(visitor.getByText('New accounts are closed')).toBeVisible()
  await expect(visitor.getByTestId('auth-tab-register')).toHaveCount(0)
})

test('delete a world by typing its id', async ({ browser }) => {
  const admin = await asAdmin(browser)
  await admin.getByRole('button', { name: 'Manage My First World!' }).click()
  const remove = admin.getByRole('button', { name: 'Delete world' })
  await expect(remove).toBeDisabled()
  await admin.getByLabel("The world's id").fill('my-first-world')
  await remove.click()
  await expect(admin.getByTestId('no-universes')).toBeVisible()
})

test('change your own password', async ({ browser }) => {
  const page = await asAdmin(browser)
  const other = await asAdmin(browser)
  // (the newer login ended the first page's)
  await page.reload()
  await submitLogin(page, ADMIN.username, ADMIN.password)
  await expect(page.getByTestId('enter-world')).toBeVisible()

  await page.getByRole('button', { name: 'Change password' }).click()
  const dialog = page.getByTestId('password-dialog')
  await dialog.getByLabel('Current password').fill('not-it-at-all')
  await dialog.getByLabel('New password', { exact: true }).fill(PASSWORD)
  await dialog.getByLabel('New password again').fill('something else')
  await dialog.getByRole('button', { name: 'Change password' }).click()
  await expect(dialog.getByRole('alert')).toContainText('differ')
  await dialog.getByLabel('New password again').fill(PASSWORD)
  await dialog.getByRole('button', { name: 'Change password' }).click()
  await expect(dialog.getByRole('alert')).toContainText('current password is wrong')
  await dialog.getByLabel('Current password').fill(ADMIN.password)
  await dialog.getByRole('button', { name: 'Change password' }).click()
  await expect(dialog).toBeHidden()

  // Still logged in here, with the new token
  await page.reload()
  await expect(page.getByTestId('enter-world')).toBeVisible()
  await other.reload()
  await submitLogin(other, ADMIN.username, ADMIN.password)
  await expect(other.getByTestId('auth-error')).toBeVisible()
})
