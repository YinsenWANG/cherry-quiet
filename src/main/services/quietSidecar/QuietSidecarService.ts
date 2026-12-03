import { type ChildProcessWithoutNullStreams, spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import readline from 'node:readline'

import { application } from '@application'
import { loggerService } from '@logger'
import { BaseService, Injectable, Phase, ServicePhase } from '@main/core/lifecycle'

import {
  ensureQuietLibraryDir,
  readPersistedQuietLibraryDir,
  resolveQuietLibraryDir,
  writePersistedQuietLibraryDirAsync
} from './libraryPath'
import { hasQuietSidecarSelftestFlag, runQuietSidecarSelftest } from './runSelftest'

const logger = loggerService.withContext('QuietSidecarService')

export const DEFAULT_REQUEST_TIMEOUT_MS = 30_000
export const SWITCH_LIBRARY_TIMEOUT_MS = 10_000
export const DEFAULT_GRACEFUL_SHUTDOWN_MS = 3_000
const KILL_ESCALATION_MS = 1_000
const SIDECAR_PROTOCOL = 'ndjson-v1'

export interface QuietSidecarSaveDocInput {
  library: string
  id: string
  title?: string
  body: string
  parent?: string
  expectedSha256?: string
  opId?: string
  kind?: 'md' | 'doc' | 'board'
}

export interface QuietSidecarSaveDocResult {
  id: string
  path: string
  rel?: string
  sha256: string
  opId?: string
  replayed?: boolean
  recovered?: boolean
}

export interface QuietSidecarCreateFolderInput {
  library: string
  id?: string
  title: string
  parent?: string
  opId?: string
}

export interface QuietSidecarCreateFolderResult {
  id: string
  path: string
  rel?: string
  opId?: string
  replayed?: boolean
  recovered?: boolean
}

export interface QuietSidecarRenameInput {
  library: string
  id: string
  title: string
  expectedSha256?: string
  opId?: string
}

export interface QuietSidecarMoveInput {
  library: string
  id: string
  parent?: string | null
  expectedSha256?: string
  opId?: string
}

export interface QuietSidecarTreeMutationResult {
  id: string
  path: string
  rel?: string
  sha256: string
  opId?: string
  replayed?: boolean
  recovered?: boolean
  kind?: string
  rewrittenDocs?: string[]
}

export interface QuietSidecarDeleteInput {
  library: string
  id: string
  expectedSha256?: string
  opId?: string
}

export interface QuietSidecarDeleteResult {
  id: string
  path: string
  sha256: string
  trashed: boolean
  opId?: string
  replayed?: boolean
  recovered?: boolean
}

export interface QuietSidecarDuplicateCompletedItem {
  source_rel: string
  source_id: string
  dest_rel: string
  dest_id: string
  kind: string
  sha256?: string
  completed_at: string
}

export interface QuietSidecarDuplicateInput {
  library: string
  id: string
  title?: string
  parent?: string | null
  destId?: string
  opId?: string
}

export interface QuietSidecarDuplicateResult {
  id: string
  path: string
  rel?: string
  sha256: string
  opId?: string
  replayed?: boolean
  recovered?: boolean
  title?: string
  kind?: string
  sourceId?: string
  resultRootId?: string
  copiedCount?: number
  copiedItems?: QuietSidecarDuplicateCompletedItem[]
  rewrittenDocs?: string[]
}

export interface QuietSidecarImportAssetInput {
  library: string
  id: string
  sourcePath: string
  filename?: string
  alt?: string
  expectedSha256?: string
  opId?: string
}

export interface QuietSidecarImportAssetResult {
  id: string
  path: string
  assetPath: string
  assetRel: string
  docRelAsset?: string
  assetSha256: string
  docPath: string
  docSha256: string
  reference: string
  deduplicated: boolean
  opId?: string
  replayed?: boolean
  recovered?: boolean
}

export interface QuietSidecarImportPathsInput {
  library: string
  paths: string[]
  importKind: 'markdown' | 'folder' | 'docxml' | 'siyuan'
  parent?: string
  opId?: string
}

export interface QuietSidecarImportPathsResult {
  id: string
  path: string
  rel?: string
  importedCount: number
  createdPaths: string[]
  failedCount?: number
  opId?: string
}

export interface QuietSidecarRecoverItem {
  op_id: string
  doc_id: string
  initial_state?: string
  action: string
  path?: string
  sha256?: string
  rewritten_docs?: string[]
  asset_path?: string
  asset_rel?: string
  doc_rel_asset?: string
  asset_sha256?: string
  doc_path?: string
  doc_sha256?: string
  reference?: string
  deduplicated?: boolean
  result_root_id?: string
  source_id?: string
  copied_count?: number
  copied_items?: QuietSidecarDuplicateCompletedItem[]
  code?: string
  message?: string
}

export interface QuietSidecarRecoverResult {
  ok: boolean
  library: string
  scanned: number
  recovered: number
  conflicts: number
  code?: string
  items: QuietSidecarRecoverItem[]
}

export interface QuietSidecarReadDocInput {
  library: string
  id: string
}

export interface QuietSidecarReadDocResult {
  id: string
  path: string
  sha256: string
  title: string
  kind: string
  body: string
}

export interface QuietSidecarStatus {
  alive: boolean
  pid: number | null
  binaryPath: string
  libraryPath?: string
  protocol: string
  handshakeVerified: boolean
  supportedOps: string[]
  startedAt: string | null
  lastError: string | null
}

export interface QuietSidecarExitDetail {
  pid: number | null
  code: number | null
  signal: NodeJS.Signals | null
}

export interface QuietSidecarClientOptions {
  binaryPath: string
  requestTimeoutMs?: number
  gracefulShutdownMs?: number
  args?: string[]
  onUnexpectedExit?: (detail: QuietSidecarExitDetail) => void
}

export class QuietSidecarError extends Error {
  readonly code: string
  readonly opId?: string

  constructor(code: string, message: string, opId?: string) {
    super(message)
    this.name = 'QuietSidecarError'
    this.code = code
    if (opId !== undefined) this.opId = opId
  }
}

interface RawOkResponse {
  ok: true
  request_id?: string
  id: string
  path: string
  rel?: string
  sha256: string
  op_id?: string
  replayed?: boolean
  recovered?: boolean
  title?: string
  kind?: string
  body?: string
  rewritten_docs?: string[]
  trashed?: boolean
  asset_path?: string
  asset_rel?: string
  doc_rel_asset?: string
  asset_sha256?: string
  doc_path?: string
  doc_sha256?: string
  reference?: string
  deduplicated?: boolean
  result_root_id?: string
  source_id?: string
  copied_count?: number
  copied_items?: QuietSidecarDuplicateCompletedItem[]
  imported_count?: number
  created_paths?: string[]
  failed_count?: number
  // Recovery report fields (returned by `op: "recover"`)
  library?: string
  scanned?: number
  conflicts?: number
  items?: QuietSidecarRecoverItem[]
}

interface RawErrResponse {
  ok: false
  request_id?: string
  error?: string
  code: string
  op_id?: string
  // Recovery report fields when conflicts > 0
  library?: string
  scanned?: number
  recovered?: number
  conflicts?: number
  items?: QuietSidecarRecoverItem[]
}

type RawSidecarResponse = RawOkResponse | RawErrResponse

interface PendingRequest {
  id: string
  op: string
  resolve: (response: RawSidecarResponse) => void
  reject: (error: QuietSidecarError) => void
  timer: ReturnType<typeof setTimeout>
}

function parseSupportedOps(message: string): string[] {
  const match = message.match(/expected\s+(.+)$/i)
  if (!match) return []
  const ops: string[] = []
  for (const m of match[1].matchAll(/"([^"]+)"/g)) {
    ops.push(m[1])
  }
  return ops
}

/**
 * Low-level NDJSON-over-stdio client for the `quiet-sidecar` child process.
 * Exported separately from the Electron lifecycle wrapper so it can be unit-tested
 * directly with either the real binary or stub scripts.
 */
export class QuietSidecarClient {
  private readonly binaryPath: string
  private readonly requestTimeoutMs: number
  private readonly gracefulShutdownMs: number
  private readonly args: string[]
  private readonly onUnexpectedExit?: (detail: QuietSidecarExitDetail) => void

  private child: ChildProcessWithoutNullStreams | null = null
  private stdoutRl: readline.Interface | null = null
  private stderrRl: readline.Interface | null = null
  private nextRequestId = 0
  private readonly pending = new Map<string, PendingRequest>()
  private readonly inFlightIds: string[] = []
  private stopping = false
  private stopPromise: Promise<void> | null = null
  private exitCleanupListener: (() => void) | null = null

  private handshakeVerified = false
  private supportedOps: string[] = []
  private startedAt: string | null = null
  private lastError: string | null = null

  constructor(options: QuietSidecarClientOptions) {
    this.binaryPath = options.binaryPath
    this.requestTimeoutMs = options.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS
    this.gracefulShutdownMs = options.gracefulShutdownMs ?? DEFAULT_GRACEFUL_SHUTDOWN_MS
    this.args = options.args ?? []
    this.onUnexpectedExit = options.onUnexpectedExit
  }

  public isAlive(): boolean {
    return (
      this.child !== null &&
      this.child.exitCode === null &&
      this.child.signalCode === null &&
      !this.child.killed &&
      !this.stopping
    )
  }

  public getStatus(): QuietSidecarStatus {
    return {
      alive: this.isAlive(),
      pid: this.isAlive() ? (this.child?.pid ?? null) : null,
      binaryPath: this.binaryPath,
      protocol: SIDECAR_PROTOCOL,
      handshakeVerified: this.handshakeVerified,
      supportedOps: [...this.supportedOps],
      startedAt: this.startedAt,
      lastError: this.lastError
    }
  }

  public async start(): Promise<void> {
    if (this.isAlive()) return

    this.stopping = false
    this.stopPromise = null
    this.handshakeVerified = false
    this.supportedOps = []
    this.lastError = null

    if (!fs.existsSync(this.binaryPath)) {
      const msg = `Quiet sidecar binary not found at ${this.binaryPath}`
      this.lastError = msg
      throw new QuietSidecarError('SIDECAR_NOT_RUNNING', msg)
    }

    const child = spawn(this.binaryPath, this.args, {
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true
    })
    this.child = child
    this.startedAt = new Date().toISOString()

    // Last-resort synchronous guard so an abnormal parent exit cannot orphan sidecar.
    this.exitCleanupListener = () => {
      if (this.child && this.child.exitCode === null && !this.child.killed) {
        try {
          this.child.kill('SIGKILL')
        } catch {
          // Process already exited.
        }
      }
    }
    process.once('exit', this.exitCleanupListener)

    this.stdoutRl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity })
    this.stdoutRl.on('line', (line) => this.handleStdoutLine(line))

    this.stderrRl = readline.createInterface({ input: child.stderr, crlfDelay: Infinity })
    this.stderrRl.on('line', (line) => this.handleStderrLine(line))

    child.stdin.on('error', (err) => {
      if (!this.stopping) {
        logger.warn('Quiet sidecar stdin error', { error: err.message })
      }
    })

    child.on('error', (err) => {
      this.lastError = err.message
      logger.error('Quiet sidecar process error', err)
      this.failAllPending(new QuietSidecarError('SIDECAR_EXITED', `Quiet sidecar process error: ${err.message}`))
      this.detachChild(child)
    })

    child.on('exit', (code, signal) => {
      const expected = this.stopping
      const detail = `code=${code ?? 'null'} signal=${signal ?? 'null'}`
      const exitedPid = child.pid ?? null
      if (expected) {
        logger.info('Quiet sidecar exited cleanly', { pid: exitedPid, code, signal })
      } else {
        this.lastError = `Quiet sidecar exited unexpectedly (${detail})`
        logger.error('Quiet sidecar exited unexpectedly', { pid: exitedPid, code, signal })
      }
      this.failAllPending(new QuietSidecarError('SIDECAR_EXITED', `Quiet sidecar exited (${detail})`))
      this.detachChild(child)
      if (!expected) {
        this.onUnexpectedExit?.({ pid: exitedPid, code, signal })
      }
    })

    logger.info('Quiet sidecar process spawned', {
      pid: child.pid,
      binaryPath: this.binaryPath,
      protocol: SIDECAR_PROTOCOL
    })

    // Probe stdin/stdout immediately to prove NDJSON framing and discover supported ops.
    const handshakeStart = performance.now()
    const probe = await this.sendRaw({ op: 'handshake', library: '', id: '' })
    const handshakeLatencyMs = Number((performance.now() - handshakeStart).toFixed(2))
    const supportedOps = !probe.ok && probe.error ? parseSupportedOps(probe.error) : []
    this.handshakeVerified = true
    this.supportedOps = supportedOps

    logger.info('Quiet sidecar handshake verified', {
      pid: child.pid,
      binaryPath: this.binaryPath,
      protocol: SIDECAR_PROTOCOL,
      handshakeCode: probe.ok ? 'OK' : probe.code,
      supportedOps,
      handshakeLatencyMs
    })
  }

  public async stop(): Promise<void> {
    if (this.stopPromise) return this.stopPromise
    this.stopPromise = this.doStop()
    return this.stopPromise
  }

  public async saveDoc(input: QuietSidecarSaveDocInput): Promise<QuietSidecarSaveDocResult> {
    const hasExpected = Boolean(input.expectedSha256?.trim())
    const op = hasExpected ? 'save' : 'create'
    const payload: Record<string, unknown> = {
      op,
      library: input.library,
      id: input.id,
      body: input.body
    }
    if (input.title !== undefined) payload.title = input.title
    if (input.parent !== undefined && input.parent.trim().length > 0) payload.parent = input.parent
    if (hasExpected) payload.expected_sha256 = input.expectedSha256
    if (input.opId !== undefined) payload.op_id = input.opId
    if (input.kind !== undefined) payload.kind = input.kind

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      sha256: response.sha256,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {})
    }
  }

  public async readDoc(input: QuietSidecarReadDocInput): Promise<QuietSidecarReadDocResult> {
    const response = await this.sendRaw({
      op: 'read',
      library: input.library,
      id: input.id
    })
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      sha256: response.sha256,
      title: response.title ?? '',
      kind: response.kind ?? 'md',
      body: response.body ?? ''
    }
  }

  public async createFolder(input: QuietSidecarCreateFolderInput): Promise<QuietSidecarCreateFolderResult> {
    const payload: Record<string, unknown> = {
      op: 'create_folder',
      library: input.library,
      title: input.title
    }
    if (input.id !== undefined && input.id.trim().length > 0) payload.id = input.id
    if (input.parent !== undefined && input.parent.trim().length > 0) payload.parent = input.parent
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {})
    }
  }

  public async renameEntry(input: QuietSidecarRenameInput): Promise<QuietSidecarTreeMutationResult> {
    const payload: Record<string, unknown> = {
      op: 'rename',
      library: input.library,
      id: input.id,
      title: input.title
    }
    if (input.expectedSha256 !== undefined && input.expectedSha256.trim().length > 0) {
      payload.expected_sha256 = input.expectedSha256
    }
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      sha256: response.sha256,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {}),
      ...(response.kind !== undefined ? { kind: response.kind } : {}),
      ...(response.rewritten_docs !== undefined ? { rewrittenDocs: response.rewritten_docs } : {})
    }
  }

  public async moveEntry(input: QuietSidecarMoveInput): Promise<QuietSidecarTreeMutationResult> {
    const payload: Record<string, unknown> = {
      op: 'move',
      library: input.library,
      id: input.id
    }
    if (input.parent !== undefined && input.parent !== null && input.parent.trim().length > 0) {
      payload.parent = input.parent
    }
    if (input.expectedSha256 !== undefined && input.expectedSha256.trim().length > 0) {
      payload.expected_sha256 = input.expectedSha256
    }
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      sha256: response.sha256,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {}),
      ...(response.kind !== undefined ? { kind: response.kind } : {}),
      ...(response.rewritten_docs !== undefined ? { rewrittenDocs: response.rewritten_docs } : {})
    }
  }

  public async deleteEntry(input: QuietSidecarDeleteInput): Promise<QuietSidecarDeleteResult> {
    const payload: Record<string, unknown> = {
      op: 'delete',
      library: input.library,
      id: input.id
    }
    if (input.expectedSha256 !== undefined && input.expectedSha256.trim().length > 0) {
      payload.expected_sha256 = input.expectedSha256
    }
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      sha256: response.sha256,
      trashed: response.trashed ?? true,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {})
    }
  }

  public async duplicateEntry(input: QuietSidecarDuplicateInput): Promise<QuietSidecarDuplicateResult> {
    const payload: Record<string, unknown> = {
      op: 'duplicate',
      library: input.library,
      id: input.id
    }
    if (input.title !== undefined && input.title.trim().length > 0) payload.title = input.title
    if (input.parent !== undefined) payload.parent = input.parent === null ? '' : input.parent
    if (input.destId !== undefined && input.destId.trim().length > 0) payload.dest_id = input.destId
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      sha256: response.sha256,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {}),
      ...(response.title !== undefined ? { title: response.title } : {}),
      ...(response.kind !== undefined ? { kind: response.kind } : {}),
      ...(response.source_id !== undefined ? { sourceId: response.source_id } : {}),
      ...(response.result_root_id !== undefined ? { resultRootId: response.result_root_id } : {}),
      ...(response.copied_count !== undefined ? { copiedCount: response.copied_count } : {}),
      ...(response.copied_items !== undefined ? { copiedItems: response.copied_items } : {}),
      ...(response.rewritten_docs !== undefined ? { rewrittenDocs: response.rewritten_docs } : {})
    }
  }

  public async importAsset(input: QuietSidecarImportAssetInput): Promise<QuietSidecarImportAssetResult> {
    const payload: Record<string, unknown> = {
      op: 'import_asset',
      library: input.library,
      id: input.id,
      source_path: input.sourcePath
    }
    if (input.filename !== undefined) payload.filename = input.filename
    if (input.alt !== undefined && input.alt.trim().length > 0) payload.alt = input.alt
    if (input.expectedSha256 !== undefined && input.expectedSha256.trim().length > 0) {
      payload.expected_sha256 = input.expectedSha256
    }
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    const assetPath = response.asset_path ?? response.path
    const assetSha256 = response.asset_sha256 ?? response.sha256
    return {
      id: response.id,
      path: assetPath,
      assetPath,
      assetRel: response.asset_rel ?? '',
      ...(response.doc_rel_asset !== undefined ? { docRelAsset: response.doc_rel_asset } : {}),
      assetSha256,
      docPath: response.doc_path ?? '',
      docSha256: response.doc_sha256 ?? '',
      reference: response.reference ?? '',
      deduplicated: response.deduplicated ?? false,
      ...(response.op_id !== undefined ? { opId: response.op_id } : {}),
      ...(response.replayed !== undefined ? { replayed: response.replayed } : {}),
      ...(response.recovered !== undefined ? { recovered: response.recovered } : {})
    }
  }

  public async importPaths(input: QuietSidecarImportPathsInput): Promise<QuietSidecarImportPathsResult> {
    const payload: Record<string, unknown> = {
      op: 'import_paths',
      library: input.library,
      paths: input.paths,
      import_kind: input.importKind
    }
    if (input.parent !== undefined && input.parent.trim().length > 0) payload.parent = input.parent
    if (input.opId !== undefined) payload.op_id = input.opId

    const response = await this.sendRaw(payload)
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }

    return {
      id: response.id,
      path: response.path,
      ...(response.rel !== undefined ? { rel: response.rel } : {}),
      importedCount: response.imported_count ?? 0,
      createdPaths: response.created_paths ?? [],
      ...(response.failed_count !== undefined ? { failedCount: response.failed_count } : {}),
      ...(response.op_id !== undefined ? { opId: response.op_id } : {})
    }
  }

  public async recoverLibrary(library: string): Promise<QuietSidecarRecoverResult> {
    const response = await this.sendRaw({
      op: 'recover',
      library
    })
    if (typeof response.scanned === 'number' && Array.isArray(response.items)) {
      return {
        ok: response.ok,
        library: response.library ?? library,
        scanned: response.scanned,
        recovered: typeof response.recovered === 'number' ? response.recovered : 0,
        conflicts: response.conflicts ?? 0,
        ...(!response.ok && response.code ? { code: response.code } : {}),
        items: response.items
      }
    }
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }
    return {
      ok: true,
      library,
      scanned: 0,
      recovered: 0,
      conflicts: 0,
      items: []
    }
  }

  public async initLibrary(library: string, timeoutMs = this.requestTimeoutMs): Promise<void> {
    const response = await this.sendRaw(
      {
        op: 'init_library',
        library
      },
      timeoutMs
    )
    if (!response.ok) {
      throw new QuietSidecarError(response.code, response.error ?? response.code, response.op_id)
    }
  }

  public sendRaw(payload: Record<string, unknown>, timeoutMs = this.requestTimeoutMs): Promise<RawSidecarResponse> {
    const child = this.child
    if (!child || !this.isAlive() || child.stdin.destroyed) {
      return Promise.reject(
        new QuietSidecarError('SIDECAR_NOT_RUNNING', this.lastError ?? 'Quiet sidecar process is not running')
      )
    }

    const reqId = `req-${++this.nextRequestId}`
    const op = String(payload.op ?? 'unknown')
    const wireLine = `${JSON.stringify({ request_id: reqId, ...payload })}\n`

    return new Promise<RawSidecarResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.delete(reqId)) return
        // Leave reqId in inFlightIds as a tombstone so a late stdout line is dropped instead of shifting later calls.
        logger.warn('Quiet sidecar request timed out', { reqId, op, timeoutMs })
        reject(
          new QuietSidecarError(
            'SIDECAR_TIMEOUT',
            `Quiet sidecar request ${reqId} (${op}) timed out after ${timeoutMs}ms`
          )
        )
      }, timeoutMs)
      timer.unref?.()

      this.pending.set(reqId, { id: reqId, op, resolve, reject, timer })
      this.inFlightIds.push(reqId)

      try {
        child.stdin.write(wireLine, 'utf8', (err) => {
          if (!err) return
          const entry = this.pending.get(reqId)
          if (!entry) return
          clearTimeout(entry.timer)
          this.pending.delete(reqId)
          const idx = this.inFlightIds.indexOf(reqId)
          if (idx !== -1) this.inFlightIds.splice(idx, 1)
          reject(
            new QuietSidecarError(
              'SIDECAR_IO_ERROR',
              `Failed to write request ${reqId} to sidecar stdin: ${err.message}`
            )
          )
        })
      } catch (err) {
        clearTimeout(timer)
        this.pending.delete(reqId)
        const idx = this.inFlightIds.indexOf(reqId)
        if (idx !== -1) this.inFlightIds.splice(idx, 1)
        const message = err instanceof Error ? err.message : String(err)
        reject(
          new QuietSidecarError('SIDECAR_IO_ERROR', `Failed to write request ${reqId} to sidecar stdin: ${message}`)
        )
      }
    })
  }

  private handleStdoutLine(rawLine: string): void {
    const line = rawLine.trim()
    if (!line) return

    let parsed: RawSidecarResponse
    try {
      parsed = JSON.parse(line) as RawSidecarResponse
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err)
      logger.error('Failed to parse quiet sidecar stdout JSON', { line: line.slice(0, 500), error: message })
      const reqId = this.inFlightIds.shift()
      if (reqId) {
        const entry = this.pending.get(reqId)
        if (entry) {
          clearTimeout(entry.timer)
          this.pending.delete(reqId)
          entry.reject(new QuietSidecarError('SIDECAR_PROTOCOL_ERROR', `Malformed JSON from sidecar: ${message}`))
        }
      }
      return
    }

    // When sidecar echoes request_id, match exclusively by it so out-of-order late replies
    // cannot shift another pending request; fall back to FIFO only for legacy responses without request_id.
    let reqId: string | undefined
    if (typeof parsed.request_id === 'string') {
      reqId = parsed.request_id
      const idx = this.inFlightIds.indexOf(reqId)
      if (idx !== -1) this.inFlightIds.splice(idx, 1)
    } else {
      reqId = this.inFlightIds.shift()
    }

    if (!reqId) {
      logger.warn('Received unsolicited response from quiet sidecar', { line: line.slice(0, 500) })
      return
    }

    const entry = this.pending.get(reqId)
    if (!entry) {
      logger.warn('Discarded late quiet sidecar response for timed-out request', { reqId })
      return
    }

    clearTimeout(entry.timer)
    this.pending.delete(reqId)
    entry.resolve(parsed)
  }

  private handleStderrLine(rawLine: string): void {
    const line = rawLine.trim()
    if (!line) return
    if (line.startsWith('{') && line.includes('"event":"readback_verify"') && line.includes('"ok":true')) {
      logger.info(`[sidecar stderr] ${line}`)
      return
    }
    logger.warn(`[sidecar stderr] ${line}`)
  }

  private failAllPending(error: QuietSidecarError): void {
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer)
      entry.reject(error)
    }
    this.pending.clear()
    this.inFlightIds.length = 0
  }

  private detachChild(target: ChildProcessWithoutNullStreams): void {
    if (this.child !== target) return
    this.child = null
    this.handshakeVerified = false
    this.stdoutRl?.close()
    this.stdoutRl = null
    this.stderrRl?.close()
    this.stderrRl = null
    if (this.exitCleanupListener) {
      process.removeListener('exit', this.exitCleanupListener)
      this.exitCleanupListener = null
    }
  }

  private async doStop(): Promise<void> {
    this.stopping = true
    this.failAllPending(new QuietSidecarError('SIDECAR_STOPPING', 'Quiet sidecar is shutting down'))

    const child = this.child
    if (!child || child.exitCode !== null || child.signalCode !== null) {
      if (child) this.detachChild(child)
      return
    }

    const waitForExit = (timeoutMs: number): Promise<boolean> =>
      new Promise((resolve) => {
        if (child.exitCode !== null || child.signalCode !== null) {
          resolve(true)
          return
        }
        const onExit = () => {
          clearTimeout(timer)
          resolve(true)
        }
        const timer = setTimeout(() => {
          child.removeListener('exit', onExit)
          resolve(false)
        }, timeoutMs)
        timer.unref?.()
        child.once('exit', onExit)
      })

    logger.info('Stopping quiet sidecar gracefully by closing stdin', { pid: child.pid })
    try {
      child.stdin.end()
    } catch {
      // Stdin already closed.
    }

    if (await waitForExit(this.gracefulShutdownMs)) {
      this.detachChild(child)
      return
    }

    logger.warn('Quiet sidecar did not exit after stdin EOF; sending SIGTERM', {
      pid: child.pid,
      gracefulShutdownMs: this.gracefulShutdownMs
    })
    try {
      child.kill('SIGTERM')
    } catch {
      // Ignore if already gone.
    }

    if (await waitForExit(KILL_ESCALATION_MS)) {
      this.detachChild(child)
      return
    }

    logger.error('Quiet sidecar did not exit after SIGTERM; sending SIGKILL', { pid: child.pid })
    try {
      child.kill('SIGKILL')
    } catch {
      // Ignore if already gone.
    }

    await waitForExit(KILL_ESCALATION_MS)
    this.detachChild(child)
  }
}

const AUTO_RESPAWN_WINDOW_MS = 30_000
const AUTO_RESPAWN_MAX_IN_WINDOW = 5
const AUTO_RESPAWN_BASE_DELAY_MS = 100
const AUTO_RESPAWN_MAX_DELAY_MS = 2_000

/**
 * Manages the `quiet-sidecar` native child process for Cherry Studio's main process.
 * Spawns during bootstrap, routes NDJSON requests with timeout and correlation tracking,
 * auto-respawns & recovers library journals on unexpected crash, logs stderr, and terminates cleanly on shutdown.
 */
@Injectable('QuietSidecarService')
@ServicePhase(Phase.BeforeReady)
export class QuietSidecarService extends BaseService {
  private client: QuietSidecarClient | null = null
  private activeLibraryPath: string | null = null
  private stateFilePath: string | null = null
  private stopping = false
  private respawnPromise: Promise<void> | null = null
  private respawnTimer: ReturnType<typeof setTimeout> | null = null
  private crashTimestamps: number[] = []

  protected async onInit(): Promise<void> {
    this.stopping = false
    this.stateFilePath = application.getPath('feature.quiet_md.state_file')
    const persisted = readPersistedQuietLibraryDir(this.stateFilePath)
    const documentsDir = application.getPath('sys.documents')
    const resolved = resolveQuietLibraryDir(process.argv, process.env, persisted, documentsDir)
    this.activeLibraryPath = ensureQuietLibraryDir(resolved)

    const binaryPath = application.getPath('feature.quiet_md.sidecar_file')
    this.client = new QuietSidecarClient({
      binaryPath,
      onUnexpectedExit: (detail) => this.handleUnexpectedExit(detail)
    })

    try {
      await this.client.start()
      await this.ensureLibraryInitialized(this.activeLibraryPath)
      const startupRecovery = await this.client.recoverLibrary(this.activeLibraryPath)
      if (startupRecovery.scanned > 0) {
        logger.info('Quiet sidecar startup library recovery completed', {
          libraryPath: this.activeLibraryPath,
          scanned: startupRecovery.scanned,
          recovered: startupRecovery.recovered,
          conflicts: startupRecovery.conflicts
        })
      }
    } catch (error) {
      logger.error('Failed to start quiet sidecar during init', error as Error)
    }
  }

  private handleUnexpectedExit(detail: QuietSidecarExitDetail): void {
    if (this.stopping || !this.client) return
    const now = Date.now()
    this.crashTimestamps = this.crashTimestamps.filter((ts) => now - ts <= AUTO_RESPAWN_WINDOW_MS)
    this.crashTimestamps.push(now)

    if (this.crashTimestamps.length > AUTO_RESPAWN_MAX_IN_WINDOW) {
      logger.error('Quiet sidecar crashed too many times in window; pausing automatic respawn until next request', {
        ...detail,
        crashesInWindow: this.crashTimestamps.length
      })
      return
    }

    const delayMs = Math.min(
      AUTO_RESPAWN_MAX_DELAY_MS,
      AUTO_RESPAWN_BASE_DELAY_MS * 2 ** (this.crashTimestamps.length - 1)
    )
    logger.warn('Scheduling automatic quiet sidecar respawn after unexpected exit', {
      ...detail,
      delayMs,
      attempt: this.crashTimestamps.length
    })
    if (this.respawnTimer) {
      clearTimeout(this.respawnTimer)
    }
    this.respawnTimer = setTimeout(() => {
      this.respawnTimer = null
      void this.ensureRespawned('unexpected_exit').catch((error) => {
        logger.error('Automatic quiet sidecar respawn failed', error as Error)
      })
    }, delayMs)
    this.respawnTimer.unref?.()
  }

  public async ensureRespawned(reason: 'unexpected_exit' | 'on_demand' | 'retry_after_exit'): Promise<void> {
    if (this.stopping) {
      throw new QuietSidecarError('SIDECAR_STOPPING', 'Quiet sidecar is shutting down')
    }
    if (!this.client) {
      throw new QuietSidecarError('SIDECAR_NOT_RUNNING', 'QuietSidecarService has not been initialized')
    }
    if (this.client.isAlive()) return
    if (this.respawnPromise) return this.respawnPromise

    if (this.respawnTimer) {
      clearTimeout(this.respawnTimer)
      this.respawnTimer = null
    }

    const client = this.client
    this.respawnPromise = (async () => {
      if (this.stopping) {
        throw new QuietSidecarError('SIDECAR_STOPPING', 'Quiet sidecar is shutting down')
      }
      await client.start()
      const libraryPath = this.getLibraryPath()
      await this.ensureLibraryInitialized(libraryPath)
      const recovery = await client.recoverLibrary(libraryPath)
      const pid = client.getStatus().pid
      logger.info('Quiet sidecar respawned and recovered library', {
        reason,
        pid,
        libraryPath,
        scanned: recovery.scanned,
        recovered: recovery.recovered,
        conflicts: recovery.conflicts
      })
      try {
        application.get('IpcApiService').broadcast('quiet_md.sidecar_recovered', {
          pid,
          libraryPath,
          reason,
          scanned: recovery.scanned,
          recovered: recovery.recovered,
          conflicts: recovery.conflicts,
          items: recovery.items.map((item) => ({
            op_id: item.op_id,
            doc_id: item.doc_id,
            action: item.action,
            ...(item.path !== undefined ? { path: item.path } : {}),
            ...(item.sha256 !== undefined ? { sha256: item.sha256 } : {}),
            ...(item.code !== undefined ? { code: item.code } : {}),
            ...(item.message !== undefined ? { message: item.message } : {})
          }))
        })
      } catch (broadcastErr) {
        logger.warn('Could not broadcast quiet_md.sidecar_recovered event', {
          error: broadcastErr instanceof Error ? broadcastErr.message : String(broadcastErr)
        })
      }
    })().finally(() => {
      this.respawnPromise = null
    })

    return this.respawnPromise
  }

  private async withAutoRespawn<T>(fn: (client: QuietSidecarClient) => Promise<T>): Promise<T> {
    if (this.stopping) {
      throw new QuietSidecarError('SIDECAR_STOPPING', 'Quiet sidecar is shutting down')
    }
    if (!this.client) {
      throw new QuietSidecarError('SIDECAR_NOT_RUNNING', 'QuietSidecarService has not been initialized')
    }
    if (!this.client.isAlive()) {
      await this.ensureRespawned('on_demand')
    }
    try {
      return await fn(this.client)
    } catch (error) {
      if (
        !this.stopping &&
        error instanceof QuietSidecarError &&
        (error.code === 'SIDECAR_EXITED' || error.code === 'SIDECAR_NOT_RUNNING')
      ) {
        await this.ensureRespawned('retry_after_exit')
        return await fn(this.client)
      }
      throw error
    }
  }

  private async ensureLibraryInitialized(libraryPath: string): Promise<void> {
    if (!this.client?.isAlive()) return
    try {
      await this.client.initLibrary(libraryPath)
    } catch (error) {
      logger.warn('Failed to initialize Quiet library metadata via sidecar', {
        libraryPath,
        error: error instanceof Error ? error.message : String(error)
      })
    }
  }

  protected onAllReady(): void {
    if (!hasQuietSidecarSelftestFlag()) return
    void runQuietSidecarSelftest().catch((error) => {
      logger.error('Quiet sidecar selftest crashed', error as Error)
      application.forceExit(1)
    })
  }

  protected async onStop(): Promise<void> {
    this.stopping = true
    if (this.respawnTimer) {
      clearTimeout(this.respawnTimer)
      this.respawnTimer = null
    }
    await this.client?.stop()
  }

  protected async onDestroy(): Promise<void> {
    this.stopping = true
    if (this.respawnTimer) {
      clearTimeout(this.respawnTimer)
      this.respawnTimer = null
    }
    await this.client?.stop()
    this.client = null
  }

  public getLibraryPath(): string {
    if (this.activeLibraryPath) return this.activeLibraryPath
    const resolved = resolveQuietLibraryDir(process.argv, process.env, undefined, application.getPath('sys.documents'))
    this.activeLibraryPath = ensureQuietLibraryDir(resolved)
    return this.activeLibraryPath
  }

  public async setLibraryPath(nextPath: string): Promise<string> {
    const trimmed = nextPath.trim()
    if (!trimmed) {
      throw new QuietSidecarError('INVALID_PATH', 'Library path must not be empty')
    }
    const resolved = path.resolve(trimmed)
    let stat: fs.Stats
    try {
      stat = await fs.promises.stat(resolved)
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      const detail = error instanceof Error ? error.message : String(error)
      if (code === 'EACCES' || code === 'EPERM') {
        throw new QuietSidecarError('PERMISSION_DENIED', `Library directory is not accessible: ${detail}`)
      }
      throw new QuietSidecarError('INVALID_PATH', `Library directory does not exist: ${detail}`)
    }
    if (!stat.isDirectory()) {
      throw new QuietSidecarError('INVALID_PATH', `Library path is not a directory: ${resolved}`)
    }
    try {
      await fs.promises.access(resolved, fs.constants.R_OK)
      await fs.promises.readdir(resolved)
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      const detail = error instanceof Error ? error.message : String(error)
      if (code === 'EACCES' || code === 'EPERM') {
        throw new QuietSidecarError('PERMISSION_DENIED', `Library directory is not readable: ${detail}`)
      }
      throw new QuietSidecarError('IO_ERROR', `Failed to read library directory: ${detail}`)
    }

    // Validate and initialize target library via sidecar before mutating activeLibraryPath.
    if (this.client) {
      await this.withAutoRespawn((client) => client.initLibrary(resolved, SWITCH_LIBRARY_TIMEOUT_MS))
    }

    this.activeLibraryPath = resolved
    if (this.stateFilePath) {
      try {
        await writePersistedQuietLibraryDirAsync(this.stateFilePath, resolved)
      } catch (error) {
        logger.warn('Failed to persist selected Quiet library path', {
          stateFilePath: this.stateFilePath,
          error: error instanceof Error ? error.message : String(error)
        })
      }
    }
    logger.info('Switched active Quiet library directory', { libraryPath: resolved })
    return resolved
  }

  public getStatus(): QuietSidecarStatus {
    const libraryPath = this.getLibraryPath()
    if (!this.client) {
      return {
        alive: false,
        pid: null,
        binaryPath: application.getPath('feature.quiet_md.sidecar_file'),
        libraryPath,
        protocol: SIDECAR_PROTOCOL,
        handshakeVerified: false,
        supportedOps: [],
        startedAt: null,
        lastError: 'QuietSidecarService has not been initialized'
      }
    }
    return {
      ...this.client.getStatus(),
      libraryPath
    }
  }

  public async saveDoc(input: QuietSidecarSaveDocInput): Promise<QuietSidecarSaveDocResult> {
    return this.withAutoRespawn((client) => client.saveDoc(input))
  }

  public async readDoc(input: QuietSidecarReadDocInput): Promise<QuietSidecarReadDocResult> {
    return this.withAutoRespawn((client) => client.readDoc(input))
  }

  public async createFolder(input: QuietSidecarCreateFolderInput): Promise<QuietSidecarCreateFolderResult> {
    return this.withAutoRespawn((client) => client.createFolder(input))
  }

  public async renameEntry(input: QuietSidecarRenameInput): Promise<QuietSidecarTreeMutationResult> {
    return this.withAutoRespawn((client) => client.renameEntry(input))
  }

  public async moveEntry(input: QuietSidecarMoveInput): Promise<QuietSidecarTreeMutationResult> {
    return this.withAutoRespawn((client) => client.moveEntry(input))
  }

  public async deleteEntry(input: QuietSidecarDeleteInput): Promise<QuietSidecarDeleteResult> {
    return this.withAutoRespawn((client) => client.deleteEntry(input))
  }

  public async duplicateEntry(input: QuietSidecarDuplicateInput): Promise<QuietSidecarDuplicateResult> {
    return this.withAutoRespawn((client) => client.duplicateEntry(input))
  }

  public async importAsset(input: QuietSidecarImportAssetInput): Promise<QuietSidecarImportAssetResult> {
    return this.withAutoRespawn((client) => client.importAsset(input))
  }

  public async importPaths(input: QuietSidecarImportPathsInput): Promise<QuietSidecarImportPathsResult> {
    return this.withAutoRespawn((client) => client.importPaths(input))
  }

  public async recoverLibrary(library: string): Promise<QuietSidecarRecoverResult> {
    return this.withAutoRespawn((client) => client.recoverLibrary(library))
  }
}
