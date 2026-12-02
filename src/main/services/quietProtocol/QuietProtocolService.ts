import fs from 'node:fs'
import path from 'node:path'

import { session } from 'electron'

import { application } from '@application'
import { loggerService } from '@logger'
import { BaseService, Injectable, Phase, ServicePhase } from '@main/core/lifecycle'

import { CHERRY_QUIET_SCHEME } from './registerSchemes'

const logger = loggerService.withContext('QuietProtocolService')

export const QUIET_PROTOCOL_HOST = 'app'

export const QUIET_SUBPAGE_CSP =
  "default-src 'none'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; connect-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; font-src 'self'; frame-ancestors 'self' file: http://localhost:* http://127.0.0.1:*; base-uri 'none'; form-action 'none'"

const MIME_BY_EXT: Record<string, string> = {
  '.wasm': 'application/wasm',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.html': 'text/html; charset=utf-8',
  '.ttf': 'font/ttf',
  '.qmdb': 'application/octet-stream',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.svg': 'image/svg+xml',
  '.pdf': 'application/pdf',
  '.md': 'text/markdown; charset=utf-8'
}

export function getQuietMimeType(filePath: string): string {
  const ext = path.extname(filePath).toLowerCase()
  return MIME_BY_EXT[ext] ?? 'application/octet-stream'
}

function isWithinRoot(target: string, rootReal: string): boolean {
  return target === rootReal || target.startsWith(rootReal + path.sep)
}

/**
 * Read-only handler for `cherry-quiet://app/` backed by a static bundle root directory.
 * Exported for direct unit testing without launching Electron.
 */
export async function handleQuietProtocolRequest(request: Request, bundleRoot: string): Promise<Response> {
  if (request.method !== 'GET' && request.method !== 'HEAD') {
    return new Response('Method Not Allowed', {
      status: 405,
      headers: { Allow: 'GET, HEAD' }
    })
  }

  let url: URL
  try {
    url = new URL(request.url)
  } catch {
    return new Response('Bad Request', { status: 400 })
  }

  if (url.host !== QUIET_PROTOCOL_HOST) {
    return new Response('Not Found', { status: 404 })
  }

  let decodedPathname: string
  try {
    decodedPathname = decodeURIComponent(url.pathname)
  } catch {
    return new Response('Not Found', { status: 404 })
  }

  if (decodedPathname.includes('\0')) {
    return new Response('Forbidden', { status: 403 })
  }

  const trimmed = decodedPathname.replace(/^\/+/, '')
  const rel = trimmed.length === 0 ? 'index.html' : trimmed

  let rootReal: string
  try {
    rootReal = await fs.promises.realpath(bundleRoot)
  } catch {
    return new Response('Not Found', { status: 404 })
  }

  const candidate = path.resolve(rootReal, rel)
  if (!isWithinRoot(candidate, rootReal)) {
    return new Response('Forbidden', { status: 403 })
  }

  let real: string
  try {
    real = await fs.promises.realpath(candidate)
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === 'ENOENT' || code === 'ENOTDIR') {
      return new Response('Not Found', { status: 404 })
    }
    logger.warn('Failed to resolve quiet static asset', { rel, error })
    return new Response('Internal Server Error', { status: 500 })
  }

  if (!isWithinRoot(real, rootReal)) {
    return new Response('Forbidden', { status: 403 })
  }

  let stat: fs.Stats
  try {
    stat = await fs.promises.stat(real)
  } catch {
    return new Response('Not Found', { status: 404 })
  }

  if (!stat.isFile()) {
    return new Response('Not Found', { status: 404 })
  }

  const headers = new Headers({
    'Content-Type': getQuietMimeType(real),
    'Content-Length': String(stat.size),
    'Content-Security-Policy': QUIET_SUBPAGE_CSP,
    'X-Content-Type-Options': 'nosniff',
    'Cache-Control': 'no-cache'
  })

  if (request.method === 'HEAD') {
    return new Response(null, { status: 200, headers })
  }

  const bytes = await fs.promises.readFile(real)
  return new Response(new Uint8Array(bytes), { status: 200, headers })
}

/**
 * Serves bundled read-only quiet.md WASM static assets over `cherry-quiet://app/`.
 */
@Injectable('QuietProtocolService')
@ServicePhase(Phase.WhenReady)
export class QuietProtocolService extends BaseService {
  protected async onInit(): Promise<void> {
    const bundleRoot = application.getPath('feature.quiet_md.web_bundle')
    session.defaultSession.protocol.handle(CHERRY_QUIET_SCHEME, (request) =>
      handleQuietProtocolRequest(request, bundleRoot)
    )
    this.registerDisposable(() => session.defaultSession.protocol.unhandle(CHERRY_QUIET_SCHEME))
    logger.info('Quiet protocol handler registered', { scheme: CHERRY_QUIET_SCHEME, bundleRoot })
  }
}
