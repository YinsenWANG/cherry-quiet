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

  it('dynamically packs a real disk library for live-library.qmdb and excludes internal transient files and symlink escapes', async () => {
    const liveDir = path.join(tempDir, 'live-lib')
    fs.mkdirSync(path.join(liveDir, '.quiet/meta/dev-1'), { recursive: true })
    fs.mkdirSync(path.join(liveDir, '.quiet/local'), { recursive: true })
    fs.mkdirSync(path.join(liveDir, '.quiet/host-ops'), { recursive: true })
    fs.writeFileSync(path.join(liveDir, '.quiet/format.json'), '{"format":6,"id":"lib-1"}')
    fs.writeFileSync(path.join(liveDir, '.quiet/meta/dev-1/1.json'), '{"v":1,"items":{}}')
    fs.writeFileSync(path.join(liveDir, '.quiet/local/state.json'), '{}')
    fs.writeFileSync(path.join(liveDir, '.quiet/host-ops/op-1.json'), '{}')
    fs.writeFileSync(path.join(liveDir, 'note.md'), 'Hello live library\n')
    fs.symlinkSync(outsideFile, path.join(liveDir, 'leak.md'))

    const res = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-library.qmdb?t=123'),
      bundleRoot,
      liveDir
    )
    expect(res.status).toBe(200)
    expect(res.headers.get('Content-Type')).toBe('application/octet-stream')
    expect(res.headers.get('Cache-Control')).toBe('no-store')

    const buf = Buffer.from(await res.arrayBuffer())
    const files = new Map<string, string>()
    let off = 0
    while (off < buf.length) {
      const pathLen = buf.readUInt32LE(off)
      off += 4
      const rel = buf.subarray(off, off + pathLen).toString('utf8')
      off += pathLen
      const dataLen = buf.readUInt32LE(off)
      off += 4
      const data = buf.subarray(off, off + dataLen).toString('utf8')
      off += dataLen
      files.set(rel, data)
    }

    expect(files.get('note.md')).toBe('Hello live library\n')
    expect(files.get('.quiet/format.json')).toBe('{"format":6,"id":"lib-1"}')
    expect(files.get('.quiet/meta/dev-1/1.json')).toBe('{"v":1,"items":{}}')
    expect(files.has('.quiet/local/state.json')).toBe(false)
    expect(files.has('.quiet/host-ops/op-1.json')).toBe(false)
    expect(files.has('leak.md')).toBe(false)

    const missing = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-library.qmdb'),
      bundleRoot,
      path.join(tempDir, 'does-not-exist')
    )
    expect(missing.status).toBe(404)
  })

  it('dynamically resolves live-library.qmdb via getter when active library switches', async () => {
    const dirA = path.join(tempDir, 'switch-a')
    const dirB = path.join(tempDir, 'switch-b')
    fs.mkdirSync(dirA, { recursive: true })
    fs.mkdirSync(dirB, { recursive: true })
    fs.writeFileSync(path.join(dirA, 'A.md'), '# From A\n')
    fs.writeFileSync(path.join(dirB, 'B.md'), '# From B\n')

    let activeDir = dirA
    const getActiveDir = (): string => activeDir

    const unpackNames = async (res: Response): Promise<string[]> => {
      const buf = Buffer.from(await res.arrayBuffer())
      const names: string[] = []
      let off = 0
      while (off < buf.length) {
        const pathLen = buf.readUInt32LE(off)
        off += 4
        names.push(buf.subarray(off, off + pathLen).toString('utf8'))
        off += pathLen
        const dataLen = buf.readUInt32LE(off)
        off += 4 + dataLen
      }
      return names
    }

    const resA = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-library.qmdb?t=1'),
      bundleRoot,
      getActiveDir
    )
    expect(resA.status).toBe(200)
    expect(await unpackNames(resA)).toEqual(['A.md'])

    activeDir = dirB
    const resB = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-library.qmdb?t=2'),
      bundleRoot,
      getActiveDir
    )
    expect(resB.status).toBe(200)
    expect(await unpackNames(resB)).toEqual(['B.md'])

    fs.mkdirSync(path.join(dirB, 'EmptyFolder'), { recursive: true })
    const resEmptyDir = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-library.qmdb?t=3'),
      bundleRoot,
      getActiveDir
    )
    expect(resEmptyDir.status).toBe(200)
    expect(await unpackNames(resEmptyDir)).toContain('EmptyFolder/')
  })

  it('serves live library assets strictly under .assets/ and rejects traversal', async () => {
    const libDir = path.join(tempDir, 'live-assets-lib')
    fs.mkdirSync(path.join(libDir, '.assets'), { recursive: true })
    const pngBytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
    fs.writeFileSync(path.join(libDir, '.assets', 'abc-sample.png'), pngBytes)
    fs.writeFileSync(path.join(libDir, 'Secret.md'), 'top secret')

    const okRes = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-asset/.assets/abc-sample.png?t=1'),
      bundleRoot,
      libDir
    )
    expect(okRes.status).toBe(200)
    expect(okRes.headers.get('content-type')).toBe('image/png')
    expect(Buffer.from(await okRes.arrayBuffer())).toEqual(pngBytes)

    const outsideRes = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-asset/Secret.md'),
      bundleRoot,
      libDir
    )
    expect(outsideRes.status).toBe(403)

    const traversalRes = await handleQuietProtocolRequest(
      new Request('cherry-quiet://app/live-asset/.assets/../Secret.md'),
      bundleRoot,
      libDir
    )
    expect(traversalRes.status).toBe(403)
  })

  it('degrades gracefully on symlink cycles, unreadable files, and oversized files without returning 500', async () => {
    const complexDir = path.join(tempDir, 'complex-degrade-lib')
    fs.mkdirSync(path.join(complexDir, '子目录'), { recursive: true })
    fs.mkdirSync(path.join(complexDir, '.assets'), { recursive: true })
    fs.writeFileSync(path.join(complexDir, '中文笔记.md'), '# 中文笔记\n')
    fs.writeFileSync(path.join(complexDir, '空文件.md'), '')
    fs.writeFileSync(path.join(complexDir, '子目录', '嵌套.md'), '# 嵌套\n')
    fs.symlinkSync(complexDir, path.join(complexDir, '子目录', '循环软链'))
    fs.symlinkSync('/nonexistent/target', path.join(complexDir, '悬空软链.md'))

    const badFile = path.join(complexDir, '不可读文件.md')
    fs.writeFileSync(badFile, 'blocked')
    fs.chmodSync(badFile, 0o000)

    const bigAsset = path.join(complexDir, '.assets', 'huge-media.bin')
    fs.writeFileSync(bigAsset, Buffer.alloc(9 * 1024 * 1024, 0x61))

    const bigFile = path.join(complexDir, 'huge-root.bin')
    fs.writeFileSync(bigFile, Buffer.alloc(17 * 1024 * 1024, 0x62))

    try {
      const res = await handleQuietProtocolRequest(
        new Request('cherry-quiet://app/live-library.qmdb?t=999'),
        bundleRoot,
        complexDir
      )
      expect(res.status).toBe(200)

      const buf = Buffer.from(await res.arrayBuffer())
      const files = new Map<string, Buffer>()
      let off = 0
      while (off < buf.length) {
        const pathLen = buf.readUInt32LE(off)
        off += 4
        const rel = buf.subarray(off, off + pathLen).toString('utf8')
        off += pathLen
        const dataLen = buf.readUInt32LE(off)
        off += 4
        files.set(rel, buf.subarray(off, off + dataLen))
        off += dataLen
      }

      expect(files.get('中文笔记.md')?.toString('utf8')).toBe('# 中文笔记\n')
      expect(files.get('空文件.md')?.byteLength).toBe(0)
      expect(files.get('子目录/嵌套.md')?.toString('utf8')).toBe('# 嵌套\n')
      expect(files.has('不可读文件.md')).toBe(false)
      expect(files.has('huge-root.bin')).toBe(false)
      expect(files.has('.assets/huge-media.bin')).toBe(false)
      expect(files.get('.web/lazy')?.toString('utf8')).toContain('.assets/huge-media.bin')
    } finally {
      fs.chmodSync(badFile, 0o644)
    }

    const unreadableRoot = path.join(tempDir, 'unreadable-root')
    fs.mkdirSync(unreadableRoot, { recursive: true })
    fs.chmodSync(unreadableRoot, 0o000)
    try {
      const rootRes = await handleQuietProtocolRequest(
        new Request('cherry-quiet://app/live-library.qmdb?t=1000'),
        bundleRoot,
        unreadableRoot
      )
      expect(rootRes.status).toBe(403)
    } finally {
      fs.chmodSync(unreadableRoot, 0o755)
    }
  })
})
