import { randomUUID } from 'node:crypto'
import { createServer } from 'node:http'
import { test, expect, enterWorld, command, terminal } from './fixtures'
import { ADMIN, startServer, stopServer } from './server'

const opaquePng = 'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAYAAADED76LAAAACXBIWXMAAAABAAAAAQBPJcTWAAAAEklEQVR4nGP432/2Hx9mGBkKADR9sMHfxtmGAAAAAElFTkSuQmCC'
const spritePng = 'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAYAAADED76LAAAACXBIWXMAAAABAAAAAQBPJcTWAAAAEklEQVR4nGNonGNZjw8zjAwFAIasdUGxIEDFAAAAAElFTkSuQmCC'

test('art appears live, can use a reference, and follows an object', async ({ browser }) => {
  const calls: Array<{ url?: string; body: Record<string, unknown> }> = []
  const key = randomUUID()
  let releaseEdit = () => {}
  const edit = new Promise<void>(resolve => { releaseEdit = resolve })
  const mock = createServer(async (request, response) => {
    try {
      const chunks: Buffer[] = []
      for await (const chunk of request) chunks.push(chunk)
      const body = JSON.parse(Buffer.concat(chunks).toString())
      calls.push({ url: request.url, body })
      if (request.headers.authorization !== `Bearer ${key}`) {
        response.writeHead(401).end()
        return
      }
      if (String(body.prompt).includes('warmer lantern light')) await edit
      if (String(body.prompt).includes('pretend the provider failed')) {
        response.writeHead(503).end()
        return
      }
      const png = request.url === '/v1/images/edits' || body.background === 'transparent' ? spritePng : opaquePng
      response.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify({ data: [{ b64_json: png }] }))
    } catch {
      response.writeHead(400).end()
    }
  })
  await new Promise<void>((resolve, reject) => {
    mock.once('error', reject)
    mock.listen(0, '127.0.0.1', resolve)
  })
  const address = mock.address()
  if (!address || typeof address === 'string') throw new Error('Image mock did not bind')

  const adminContext = await browser.newContext()
  const playerContext = await browser.newContext()
  let server: Awaited<ReturnType<typeof startServer>> | undefined
  try {
    server = await startServer({
      OPENAI_API_KEY: key,
      OPENAI_IMAGE_API_URL: `http://127.0.0.1:${address.port}/v1`,
      MUDD_AUTO_ROOM_ART: '1',
    })
    const admin = await adminContext.newPage()
    await admin.goto(server.url)
    await admin.getByTestId('auth-username').fill(ADMIN.username)
    await admin.getByTestId('auth-password').fill(ADMIN.password)
    await admin.getByTestId('auth-submit').click()
    await enterWorld(admin)
    const background = admin.locator('.scene-backdrop')
    await expect.poll(() => background.evaluate(img => (img as HTMLImageElement).naturalWidth)).toBe(8)
    const original = await background.getAttribute('src')
    expect(original).toMatch(/^\/images\/[a-f0-9]{64}$/)
    expect(calls[0]).toMatchObject({
      url: '/v1/images/generations',
      body: { background: 'opaque', size: '1536x1024' },
    })

    const player = await playerContext.newPage()
    await player.goto(server.url)
    await player.getByTestId('auth-tab-register').click()
    await player.getByTestId('auth-username').fill('art_observer')
    await player.getByTestId('auth-password').fill('room-art-test-password')
    await player.getByTestId('auth-submit').click()
    await enterWorld(player)
    await expect(player.locator('.scene-backdrop')).toHaveAttribute('src', original!)
    expect(calls).toHaveLength(1)
    await expect(player.getByText('Art studio')).toHaveCount(0)
    await command(player, 'roomart')
    await expect(terminal(player)).toContainText('Room art requires builder access.')

    await admin.getByText('Art studio').click()
    await admin.getByLabel('Art direction').fill('warmer lantern light')
    await admin.getByLabel('Use current art as a reference').check()
    await admin.getByRole('button', { name: 'Generate background' }).click()
    await expect(admin.getByRole('button', { name: 'Generating…' })).toBeDisabled()
    await expect(background).toHaveAttribute('src', original!)
    releaseEdit()
    await expect(terminal(admin)).toContainText('Art for Cave Entrance is ready.')
    await expect(player.locator('.scene-backdrop')).not.toHaveAttribute('src', original!)
    expect(calls[1]).toMatchObject({
      url: '/v1/images/edits',
      body: { images: [{ image_url: `data:image/png;base64,${opaquePng}` }] },
    })

    const revised = await background.getAttribute('src')
    await admin.getByLabel('Art direction').fill('pretend the provider failed')
    await admin.getByRole('button', { name: 'Generate background' }).click()
    await expect(terminal(admin)).toContainText('OpenAI Images returned HTTP 503.')
    await expect(background).toHaveAttribute('src', revised!)

    await admin.getByLabel('Subject').selectOption('/weapons/rusty-sword')
    await admin.getByLabel('Art direction').fill('tarnished steel')
    await admin.getByRole('button', { name: 'Generate sprite' }).click()
    const item = player.getByRole('group', { name: 'Scene in Cave Entrance' })
      .getByRole('button', { name: 'Rusty Short Sword' })
    await expect(item.locator('img')).toHaveAttribute('src', /^\/images\/[a-f0-9]{64}$/)
    expect(calls[3]).toMatchObject({
      url: '/v1/images/generations',
      body: { background: 'transparent', size: '1024x1024' },
    })
    await command(admin, 'take sword')
    await expect(item).toHaveCount(0)
    await expect(admin.getByRole('button', { name: 'Generate sprite' })).toBeDisabled()
    await command(admin, 'drop sword')
    await expect(item.locator('img')).toHaveAttribute('src', /^\/images\/[a-f0-9]{64}$/)
    await expect(admin.getByRole('button', { name: 'Generate sprite' })).toBeEnabled()
  } finally {
    releaseEdit()
    await adminContext.close()
    await playerContext.close()
    if (server) stopServer(server)
    mock.closeAllConnections()
    await new Promise<void>(resolve => mock.close(() => resolve()))
  }
})
