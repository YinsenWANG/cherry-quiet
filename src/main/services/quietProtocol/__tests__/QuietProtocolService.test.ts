import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import { afterAll, beforeAll, describe, expect, it } from 'vitest'

import { handleQuietProtocolRequest, QUIET_SUBPAGE_CSP } from '../QuietProtocolService'

describe('QuietProtocolService', () => {
  let tempDir: string
  let bundleRoot: string
  let outsideFile: string

  beforeAll(() => {
    tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'quiet-protocol-test-'))
    bundleRoot = path.join(tempDir, 'bundle')
    outsideFile = path.join(tempDir, 'secret.txt')
    fs.mkdirSync(path.join(bundleRoot, 'fonts'), { recursive: true })
    fs.mkdirSync(path.join(bundleRoot, 'libraries/zh/.assets'), { recursive: true })

    fs.writeFileSync(path.join(bundleRoot, 'index.html'), '<!doctype html><html></html>')
    fs.writeFileSync(path.join(bundleRoot, 'quiet_md.js'), 'export default function() {}')
    fs.writeFileSync(path.join(bundleRoot, 'quiet_md_bg.wasm'), new Uint8Array([0x00, 0x61, 0x73, 0x6d]))
    fs.writeFileSync(path.join(bundleRoot, 'quiet-boot.css'), 'body { margin: 0; }')
    fs.writeFileSync(path.join(bundleRoot, 'fonts/Inter-Regular.ttf'), new Uint8Array([1, 2, 3]))
    fs.writeFileSync(path.join(bundleRoot, 'libraries/zh.qmdb'), new Uint8Array([4, 5, 6]))
    fs.writeFileSync(path.join(bundleRoot, 'libraries/zh/.assets/sample.jpg'), new Uint8Array([0xff, 0xd8]))
    fs.writeFileSync(outsideFile, 'top-secret')
    fs.symlinkSync(outsideFile, path.join(bundleRoot, 'escape-link.txt'))
  })

  afterAll(() => {
    fs.rmSync(tempDir, { recursive: true, force: true })
  })

  it('serves index.html for root path with strict CSP and MIME type', async () => {
    const res = await handleQuietProtocolRequest(new Request('cherry-quiet://app/?lib=zh'), bundleRoot)
    expect(res.status).toBe(200)
    expect(res.headers.get('Content-Type')).toBe('text/html; charset=utf-8')
    expect(res.headers.get('Content-Security-Policy')).toBe(QUIET_SUBPAGE_CSP)
    expect(await res.text()).toContain('<!doctype html>')
  })

  it('returns exact MIME types for wasm, js, css, ttf, qmdb, and images', async () => {
    const cases: Array<[string, string]> = [
      ['cherry-quiet://app/quiet_md_bg.wasm', 'application/wasm'],
      ['cherry-quiet://app/quiet_md.js', 'text/javascript; charset=utf-8'],
      ['cherry-quiet://app/quiet-boot.css', 'text/css; charset=utf-8'],
      ['cherry-quiet://app/fonts/Inter-Regular.ttf', 'font/ttf'],
      ['cherry-quiet://app/libraries/zh.qmdb', 'application/octet-stream'],
      ['cherry-quiet://app/libraries/zh/.assets/sample.jpg', 'image/jpeg']
    ]
    for (const [url, expectedMime] of cases) {
      const res = await handleQuietProtocolRequest(new Request(url), bundleRoot)
      expect(res.status).toBe(200)
      expect(res.headers.get('Content-Type')).toBe(expectedMime)
    }
  })

  it('supports HEAD without response body', async () => {
    const res = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/quiet_md_bg.wasm', { method: 'HEAD' }),
      bundleRoot
    )
    expect(res.status).toBe(200)
    expect(res.headers.get('Content-Length')).toBe('4')
    expect(await res.arrayBuffer()).toEqual(new ArrayBuffer(0))
  })

  it('rejects non-GET/HEAD methods with 405', async () => {
    const res = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/index.html', { method: 'POST' }),
      bundleRoot
    )
    expect(res.status).toBe(405)
  })

  it('rejects unknown host with 404', async () => {
    const res = await handleQuietProtocolRequest(new Request('cherry-quiet://evil/index.html'), bundleRoot)
    expect(res.status).toBe(404)
  })

  it('returns 404 on malformed URI encoding', async () => {
    const res = await handleQuietProtocolRequest(new Request('cherry-quiet://app/%E0%A4%A'), bundleRoot)
    expect(res.status).toBe(404)
  })

  it('blocks path traversal and symlink escape with 403', async () => {
    const traversal = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/%2e%2e%2fsecret.txt'),
      bundleRoot
    )
    expect(traversal.status).toBe(403)

    const symlink = await handleQuietProtocolRequest(new Request('cherry-quiet://app/escape-link.txt'), bundleRoot)
    expect(symlink.status).toBe(403)
  })
})
