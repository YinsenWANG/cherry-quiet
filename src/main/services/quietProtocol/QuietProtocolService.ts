import fs from 'node:fs'
import path from 'node:path'

import { session } from 'electron'

import { application } from '@application'
import { loggerService } from '@logger'
import { BaseService, Injectable, Phase, ServicePhase } from '@main/core/lifecycle'

import { CHERRY_QUIET_SCHEME } from './registerSchemes'

const logger = loggerService.withContext('QuietProtocolService')

export const QUIET_PROTOCOL_HOST = 'app'
export const LIVE_LIBRARY_BUNDLE_PATH = 'live-library.qmdb'
export const LIVE_ASSET_PREFIX = 'live-asset/'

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

const SKIP_FILE_NAMES = new Set(['.DS_Store'])
const SKIP_QUIET_INTERNAL_ENTRIES = new Set([
  'local',
  'host-ops',
  'history',
  'sidecar-ids.json',
  'sidecar-op-receipts.json'
])
const MAX_WALK_DEPTH = 64
const MAX_INLINE_ASSET_BYTES = 8 * 1024 * 1024
const MAX_INLINE_FILE_BYTES = 16 * 1024 * 1024
const MAX_TOTAL_PACK_BYTES = 128 * 1024 * 1024
const EVENT_LOOP_YIELD_BUDGET_MS = 16

interface SerializedError {
  name: string
  message: string
  code?: string
  stack?: string
}

function serializeError(error: unknown): SerializedError {
  if (error instanceof Error) {
    const code = (error as NodeJS.ErrnoException).code
    return {
      name: error.name,
      message: error.message,
      ...(code !== undefined ? { code: String(code) } : {}),
      ...(error.stack ? { stack: error.stack } : {})
    }
  }
  return { name: 'UnknownError', message: String(error) }
}

function yieldToEventLoop(): Promise<void> {
  return new Promise((resolve) => setImmediate(resolve))
}

export function getQuietMimeType(filePath: string): string {
  const ext = path.extname(filePath).toLowerCase()
  return MIME_BY_EXT[ext] ?? 'application/octet-stream'
}

function isWithinRoot(target: string, rootReal: string): boolean {
  return target === rootReal || target.startsWith(rootReal + path.sep)
}

function shouldSkipLibraryEntry(relPath: string, name: string): boolean {
  const lower = name.toLowerCase()
  if (
    SKIP_FILE_NAMES.has(name) ||
    lower.endsWith('.bak') ||
    lower.endsWith('.lock') ||
    lower.endsWith('.sidecar.tmp') ||
    lower.endsWith('.sqlite-wal') ||
    lower.endsWith('.sqlite-shm') ||
    lower.endsWith('.sqlite-journal')
  ) {
    return true
  }
  if (relPath.startsWith('.quiet/')) {
    const firstSegment = relPath.slice('.quiet/'.length).split('/')[0]
    if (SKIP_QUIET_INTERNAL_ENTRIES.has(firstSegment)) return true
  }
  return false
}

/**
 * Packs a real disk Quiet library directory into the uncompressed `.qmdb` wire
 * format (`[u32 LE pathLen][utf8 relPath][u32 LE dataLen][bytes]...`) consumed
 * by quiet.md's WASM `unpack()` loader.
 *
 * Tolerates symlink cycles, unreadable files/subdirectories, and oversized files
 * by logging structured warnings and degrading gracefully instead of failing the
 * whole library, and yields cooperatively to avoid blocking the main thread.
 */
export async function packLiveLibraryQmdb(
  libraryDir: string,
  scanState?: { currentPath?: string }
): Promise<Uint8Array> {
  const startedAt = performance.now()
  if (scanState) scanState.currentPath = libraryDir
  const rootReal = await fs.promises.realpath(libraryDir)
  if (scanState) scanState.currentPath = rootReal
  const rootStat = await fs.promises.stat(rootReal)
  if (!rootStat.isDirectory()) {
    const err = new Error(`Not a directory: ${libraryDir}`) as NodeJS.ErrnoException
    err.code = 'ENOTDIR'
    throw err
  }
  await fs.promises.access(rootReal, fs.constants.R_OK)

  const chunks: Uint8Array[] = []
  let totalBytes = 0
  let packedFiles = 0
  let skippedCount = 0
  const lazyAssetPaths: string[] = []
  const visitedDirs = new Set<string>([rootReal])
  let lastYieldAt = performance.now()

  const maybeYield = async (): Promise<void> => {
    if (performance.now() - lastYieldAt >= EVENT_LOOP_YIELD_BUDGET_MS) {
      await yieldToEventLoop()
      lastYieldAt = performance.now()
    }
  }

  const pushEntry = (rel: string, data: Uint8Array): void => {
    const relBuf = Buffer.from(rel, 'utf8')
    const relLen = Buffer.allocUnsafe(4)
    relLen.writeUInt32LE(relBuf.byteLength, 0)
    const dataLen = Buffer.allocUnsafe(4)
    dataLen.writeUInt32LE(data.byteLength, 0)
    chunks.push(relLen, relBuf, dataLen)
    totalBytes += 8 + relBuf.byteLength
    if (data.byteLength > 0) {
      chunks.push(data)
      totalBytes += data.byteLength
    }
  }

  const walk = async (absDir: string, relPrefix: string, depth: number): Promise<void> => {
    if (depth > MAX_WALK_DEPTH) {
      skippedCount++
      logger.warn('Skipping directory exceeding max walk depth while packing live quiet library', {
        liveLibraryRoot: libraryDir,
        relPath: relPrefix,
        absPath: absDir,
        maxDepth: MAX_WALK_DEPTH
      })
      return
    }

    if (scanState) scanState.currentPath = absDir
    let entries: fs.Dirent[]
    try {
      entries = await fs.promises.readdir(absDir, { withFileTypes: true })
    } catch (error) {
      if (depth === 0) throw error
      skippedCount++
      logger.warn('Skipping unreadable directory while packing live quiet library', {
        liveLibraryRoot: libraryDir,
        relPath: relPrefix,
        absPath: absDir,
        error: serializeError(error)
      })
      return
    }

    entries.sort((a, b) => a.name.localeCompare(b.name))
    for (const entry of entries) {
      await maybeYield()
      const rel = relPrefix ? `${relPrefix}/${entry.name}` : entry.name
      if (shouldSkipLibraryEntry(rel, entry.name)) continue

      const absPath = path.join(absDir, entry.name)
      if (scanState) scanState.currentPath = absPath
      let realPath: string
      try {
        realPath = await fs.promises.realpath(absPath)
      } catch (error) {
        skippedCount++
        logger.warn('Skipping unresolvable entry while packing live quiet library', {
          liveLibraryRoot: libraryDir,
          relPath: rel,
          absPath,
          error: serializeError(error)
        })
        continue
      }
      if (!isWithinRoot(realPath, rootReal)) continue

      let stat: fs.Stats
      try {
        stat = await fs.promises.stat(realPath)
      } catch (error) {
        skippedCount++
        logger.warn('Skipping unstatable entry while packing live quiet library', {
          liveLibraryRoot: libraryDir,
          relPath: rel,
          absPath,
          realPath,
          error: serializeError(error)
        })
        continue
      }

      if (stat.isDirectory()) {
        if (visitedDirs.has(realPath)) {
          skippedCount++
          logger.warn('Skipping cyclic or duplicate directory symlink while packing live quiet library', {
            liveLibraryRoot: libraryDir,
            relPath: rel,
            absPath,
            realPath
          })
          continue
        }
        visitedDirs.add(realPath)
        if (!entry.name.startsWith('.')) {
          pushEntry(`${rel}/`, Buffer.alloc(0))
        }
        await walk(realPath, rel, depth + 1)
      } else if (stat.isFile()) {
        const isAsset = rel.startsWith('.assets/')
        if (isAsset && stat.size > MAX_INLINE_ASSET_BYTES) {
          lazyAssetPaths.push(rel)
          continue
        }
        if (stat.size > MAX_INLINE_FILE_BYTES) {
          skippedCount++
          logger.warn('Skipping oversized file while packing live quiet library', {
            liveLibraryRoot: libraryDir,
            relPath: rel,
            absPath,
            sizeBytes: stat.size,
            maxInlineBytes: MAX_INLINE_FILE_BYTES
          })
          continue
        }
        if (totalBytes + stat.size > MAX_TOTAL_PACK_BYTES) {
          skippedCount++
          logger.warn('Skipping file because live quiet library bundle reached size cap', {
            liveLibraryRoot: libraryDir,
            relPath: rel,
            absPath,
            sizeBytes: stat.size,
            totalBytes,
            maxTotalBytes: MAX_TOTAL_PACK_BYTES
          })
          continue
        }
        let dataBuf: Buffer
        try {
          dataBuf = await fs.promises.readFile(realPath)
        } catch (error) {
          skippedCount++
          logger.warn('Skipping unreadable file while packing live quiet library', {
            liveLibraryRoot: libraryDir,
            relPath: rel,
            absPath,
            realPath,
            error: serializeError(error)
          })
          continue
        }
        pushEntry(rel, dataBuf)
        packedFiles++
      }
    }
  }

  await walk(rootReal, '', 0)

  if (lazyAssetPaths.length > 0) {
    pushEntry('.web/lazy', Buffer.from(`${lazyAssetPaths.join('\n')}\n`, 'utf8'))
  }

  // Single allocation + time-sliced copy avoids sync Buffer.concat + Uint8Array double-copy stalls.
  const out = new Uint8Array(totalBytes)
  let offset = 0
  for (const chunk of chunks) {
    out.set(chunk, offset)
    offset += chunk.byteLength
    await maybeYield()
  }

  if (skippedCount > 0 || lazyAssetPaths.length > 0) {
    logger.info('Packed live quiet library with degradations', {
      liveLibraryRoot: libraryDir,
      packedFiles,
      skippedCount,
      lazyAssets: lazyAssetPaths.length,
      totalBytes,
      durationMs: Math.round(performance.now() - startedAt)
    })
  }

  return out
}

/**
 * Read-only handler for `cherry-quiet://app/` backed by a static bundle root directory,
 * plus dynamic `live-library.qmdb` packing from a real disk Quiet library directory.
 * Exported for direct unit testing without launching Electron.
 */
export async function handleQuietProtocolRequest(
  request: Request,
  bundleRoot: string,
  liveLibraryRoot?: string | (() => string | undefined)
): Promise<Response> {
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

  if (rel === LIVE_LIBRARY_BUNDLE_PATH) {
    const activeLibraryRoot = typeof liveLibraryRoot === 'function' ? liveLibraryRoot() : liveLibraryRoot
    if (!activeLibraryRoot) {
      return new Response('Not Found', { status: 404 })
    }
    const scanState: { currentPath?: string } = { currentPath: activeLibraryRoot }
    try {
      const packed = await packLiveLibraryQmdb(activeLibraryRoot, scanState)
      const headers = new Headers({
        'Content-Type': 'application/octet-stream',
        'Content-Length': String(packed.byteLength),
        'Content-Security-Policy': QUIET_SUBPAGE_CSP,
        'X-Content-Type-Options': 'nosniff',
        'Cache-Control': 'no-store'
      })
      if (request.method === 'HEAD') {
        return new Response(null, { status: 200, headers })
      }
      return new Response(packed as unknown as BodyInit, { status: 200, headers })
    } catch (error) {
      const details = serializeError(error)
      if (details.code === 'ENOENT' || details.code === 'ENOTDIR') {
        logger.warn('Live quiet library directory missing or not a directory', {
          liveLibraryRoot: activeLibraryRoot,
          currentPath: scanState.currentPath,
          error: details
        })
        return new Response('Not Found', { status: 404 })
      }
      if (details.code === 'EACCES' || details.code === 'EPERM') {
        logger.error('Permission denied packing live quiet library root', {
          liveLibraryRoot: activeLibraryRoot,
          currentPath: scanState.currentPath,
          error: details
        })
        return new Response('Forbidden', { status: 403 })
      }
      logger.error('Failed to pack live quiet library', {
        liveLibraryRoot: activeLibraryRoot,
        currentPath: scanState.currentPath,
        error: details
      })
      return new Response('Internal Server Error', { status: 500 })
    }
  }

  if (rel.startsWith(LIVE_ASSET_PREFIX)) {
    const activeLibraryRoot = typeof liveLibraryRoot === 'function' ? liveLibraryRoot() : liveLibraryRoot
    if (!activeLibraryRoot) {
      return new Response('Not Found', { status: 404 })
    }
    const assetRel = rel.slice(LIVE_ASSET_PREFIX.length).replace(/^\/+/, '')
    if (!assetRel || assetRel.includes('..') || !assetRel.startsWith('.assets/')) {
      return new Response('Forbidden', { status: 403 })
    }
    let assetsRootReal: string
    try {
      assetsRootReal = await fs.promises.realpath(path.join(activeLibraryRoot, '.assets'))
    } catch {
      return new Response('Not Found', { status: 404 })
    }
    const candidateAsset = path.resolve(activeLibraryRoot, assetRel)
    let realAsset: string
    try {
      realAsset = await fs.promises.realpath(candidateAsset)
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === 'ENOENT' || code === 'ENOTDIR') {
        return new Response('Not Found', { status: 404 })
      }
      return new Response('Internal Server Error', { status: 500 })
    }
    if (!isWithinRoot(realAsset, assetsRootReal)) {
      return new Response('Forbidden', { status: 403 })
    }
    let assetStat: fs.Stats
    try {
      assetStat = await fs.promises.stat(realAsset)
    } catch {
      return new Response('Not Found', { status: 404 })
    }
    if (!assetStat.isFile()) {
      return new Response('Not Found', { status: 404 })
    }
    const headers = new Headers({
      'Content-Type': getQuietMimeType(realAsset),
      'Content-Length': String(assetStat.size),
      'Content-Security-Policy': QUIET_SUBPAGE_CSP,
      'X-Content-Type-Options': 'nosniff',
      'Cache-Control': 'no-store'
    })
    if (request.method === 'HEAD') {
      return new Response(null, { status: 200, headers })
    }
    const assetBytes = await fs.promises.readFile(realAsset)
    return new Response(new Uint8Array(assetBytes), { status: 200, headers })
  }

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
 * Serves bundled read-only quiet.md WASM static assets over `cherry-quiet://app/`
 * and dynamically packs the real local Quiet library at `live-library.qmdb`.
 */
@Injectable('QuietProtocolService')
@ServicePhase(Phase.WhenReady)
export class QuietProtocolService extends BaseService {
  protected async onInit(): Promise<void> {
    const bundleRoot = application.getPath('feature.quiet_md.web_bundle')
    const getLiveLibraryRoot = (): string => application.get('QuietSidecarService').getLibraryPath()
    const initialLibraryRoot = getLiveLibraryRoot()
    session.defaultSession.protocol.handle(CHERRY_QUIET_SCHEME, (request) =>
      handleQuietProtocolRequest(request, bundleRoot, getLiveLibraryRoot)
    )
    this.registerDisposable(() => session.defaultSession.protocol.unhandle(CHERRY_QUIET_SCHEME))
    logger.info('Quiet protocol handler registered', {
      scheme: CHERRY_QUIET_SCHEME,
      bundleRoot,
      liveLibraryRoot: initialLibraryRoot
    })
  }
}
