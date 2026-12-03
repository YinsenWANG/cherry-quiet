import { AlertTriangle, Loader2, X } from 'lucide-react'
import { type FC, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'

import { Button } from '@cherrystudio/ui'
import { loggerService } from '@logger'
import { ipcApi } from '@renderer/ipc'
import { IpcError } from '@shared/ipc/errors/IpcError'

const logger = loggerService.withContext('QuietMdPage')

export const QUIET_IFRAME_ORIGIN = 'cherry-quiet://app'
const SWITCH_SET_LIBRARY_TIMEOUT_MS = 12_000
const SWITCH_IFRAME_LOAD_TIMEOUT_MS = 15_000

type SaveState = 'idle' | 'saving' | 'saved' | 'failed'

interface SaveUiState {
  state: SaveState
  code?: string
  detail?: string
  sha256?: string
}

interface ConflictState {
  docId: string
  body: string
  title?: string
  parent?: string
  docKind?: 'md' | 'doc' | 'board'
  detail?: string
  copySavedRel?: string
  busyAction?: 'save_copy' | 'reload' | null
  actionError?: string | null
}

interface IframeSaveMessage {
  kind: 'save'
  reqId: string
  id: string
  body: string
  title?: string
  parent?: string
  docKind?: 'md' | 'doc' | 'board'
  expectedSha?: string
  library?: string
}

interface IframeCreateFolderMessage {
  kind: 'create_folder'
  reqId: string
  id?: string
  title: string
  parent?: string
}

interface IframeRenameMessage {
  kind: 'rename'
  reqId: string
  id: string
  title: string
  expectedSha?: string
}

interface IframeMoveMessage {
  kind: 'move'
  reqId: string
  id: string
  parent?: string | null
  expectedSha?: string
}

interface IframeDeleteMessage {
  kind: 'delete'
  reqId: string
  id: string
  expectedSha?: string
}

interface IframeDuplicateMessage {
  kind: 'duplicate'
  reqId: string
  id: string
  title?: string
  parent?: string | null
  destId?: string
}

interface IframeImportAssetMessage {
  kind: 'import_asset'
  reqId: string
  id: string
  sourcePath: string
  filename?: string
  alt?: string
  expectedSha?: string
}

interface IframePickAssetMessage {
  kind: 'pick_asset'
  reqId: string
  id: string
  assetKind: 'image' | 'file'
  expectedSha?: string
}

interface IframeReadDocMessage {
  kind: 'read_doc'
  reqId: string
  id: string
}

interface IframePickFoldersMessage {
  kind: 'pick_folders'
  reqId: string
}

interface IframePickImportMessage {
  kind: 'pick_import'
  reqId: string
  importKind: 'markdown' | 'folder' | 'docxml' | 'siyuan'
  parent?: string
}

interface IframeReadyMessage {
  kind: 'ready'
  mode?: string
  library?: string
}

interface IframeLibraryLoadedMessage {
  kind: 'library_loaded'
  library?: string
  fileCount?: number
}

interface IframeLibraryLoadFailedMessage {
  kind: 'library_load_failed'
  library?: string
  error?: string
}

interface IframeSaveStatusMessage {
  kind: 'save_status'
  status: string
  docId?: string
  detail?: string
}

type IframeMessage =
  | IframeSaveMessage
  | IframeCreateFolderMessage
  | IframeRenameMessage
  | IframeMoveMessage
  | IframeDeleteMessage
  | IframeDuplicateMessage
  | IframeImportAssetMessage
  | IframePickAssetMessage
  | IframeReadDocMessage
  | IframePickFoldersMessage
  | IframePickImportMessage
  | IframeReadyMessage
  | IframeLibraryLoadedMessage
  | IframeLibraryLoadFailedMessage
  | IframeSaveStatusMessage

function withTimeout<T>(promise: Promise<T>, timeoutMs: number, message: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new IpcError('SIDECAR_TIMEOUT', message)), timeoutMs)
    promise.then(
      (value) => {
        clearTimeout(timer)
        resolve(value)
      },
      (err: unknown) => {
        clearTimeout(timer)
        reject(err)
      }
    )
  })
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

function buildIframeSrc(libraryPath: string, rev: number): string {
  const params = new URLSearchParams({
    mode: 'hosted',
    library: libraryPath,
    rev: String(rev)
  })
  return `${QUIET_IFRAME_ORIGIN}/?${params.toString()}`
}

function makeUuid(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID()
  }
  return `copy-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`
}

const QuietMdPage: FC = () => {
  const { t } = useTranslation()
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const libraryPathRef = useRef<string>('')
  const opSeqRef = useRef(0)
  const pickingFoldersRef = useRef(false)
  const importingRef = useRef(false)
  const pickingAssetRef = useRef(false)
  const pendingSwitchRef = useRef<{
    previousLibrary: string
    targetLibrary: string
    timer: ReturnType<typeof setTimeout>
  } | null>(null)

  const [libraryPath, setLibraryPath] = useState<string | null>(null)
  const [sidecarPid, setSidecarPid] = useState<number | null>(null)
  const [iframeRev, setIframeRev] = useState(0)
  const [switchingLibrary, setSwitchingLibrary] = useState(false)
  const [saveUi, setSaveUi] = useState<SaveUiState>({ state: 'idle' })
  const [conflict, setConflict] = useState<ConflictState | null>(null)
  const [loadError, setLoadError] = useState<string | null>(null)

  useEffect(() => {
    let active = true
    void ipcApi
      .request('quiet_md.status', {})
      .then((status) => {
        if (!active) return
        const resolved = status.libraryPath?.trim()
        if (!resolved) {
          const msg = status.lastError ?? 'Quiet library path is unavailable'
          logger.error('Quiet sidecar status did not return a libraryPath', { lastError: status.lastError })
          setLoadError(msg)
          return
        }
        libraryPathRef.current = resolved
        setSidecarPid(status.pid ?? null)
        setLoadError(null)
        setLibraryPath(resolved)
        if (!status.alive) {
          logger.warn('Quiet sidecar is not alive when opening QuietMdPage', {
            lastError: status.lastError
          })
        }
      })
      .catch((error: unknown) => {
        if (!active) return
        const message = error instanceof Error ? error.message : String(error)
        logger.error('Failed to fetch quiet_md.status', { error: message })
        setLoadError(message)
      })
    return () => {
      active = false
    }
  }, [])

  useEffect(() => {
    const unsubscribe = ipcApi.on('quiet_md.sidecar_recovered', (payload) => {
      logger.info('Received quiet_md.sidecar_recovered event in QuietMdPage', {
        pid: payload.pid,
        reason: payload.reason,
        recovered: payload.recovered,
        conflicts: payload.conflicts
      })
      setSidecarPid(payload.pid ?? null)
      setLoadError(null)
      setSaveUi((prev) =>
        prev.state === 'failed' && (prev.code === 'SIDECAR_EXITED' || prev.code === 'SIDECAR_NOT_RUNNING')
          ? { state: 'idle' }
          : prev
      )
      // Sync baselines to WASM without reloading the iframe so unsaved drafts stay intact.
      iframeRef.current?.contentWindow?.postMessage(
        {
          kind: 'sidecar_recovered',
          pid: payload.pid,
          libraryPath: payload.libraryPath,
          reason: payload.reason,
          scanned: payload.scanned,
          recovered: payload.recovered,
          conflicts: payload.conflicts,
          items: payload.items
        },
        QUIET_IFRAME_ORIGIN
      )
    })
    return () => {
      unsubscribe?.()
    }
  }, [])

  useEffect(() => {
    const clearPendingSwitch = (): void => {
      const pending = pendingSwitchRef.current
      if (pending) {
        clearTimeout(pending.timer)
        pendingSwitchRef.current = null
      }
      setSwitchingLibrary(false)
    }

    const rollbackPendingSwitch = (reason: string): void => {
      const pending = pendingSwitchRef.current
      if (!pending) {
        setSwitchingLibrary(false)
        setLoadError(reason)
        return
      }
      clearTimeout(pending.timer)
      pendingSwitchRef.current = null
      const { previousLibrary, targetLibrary } = pending
      logger.warn('Rolling back Quiet library switch after load failure or timeout', {
        previousLibrary,
        targetLibrary,
        reason
      })
      void ipcApi
        .request('quiet_md.set_library', { libraryPath: previousLibrary })
        .catch((rollbackErr: unknown) => {
          logger.error('Failed to roll back Quiet sidecar library path', {
            previousLibrary,
            error: rollbackErr instanceof Error ? rollbackErr.message : String(rollbackErr)
          })
        })
        .finally(() => {
          libraryPathRef.current = previousLibrary
          setLibraryPath(previousLibrary)
          setIframeRev((r) => r + 1)
          setSwitchingLibrary(false)
          setLoadError(reason)
        })
    }

    const handleMessage = (event: MessageEvent): void => {
      if (event.origin !== QUIET_IFRAME_ORIGIN) return
      const iframeWindow = iframeRef.current?.contentWindow
      if (!iframeWindow || event.source !== iframeWindow) return
      if (!isRecord(event.data) || typeof event.data.kind !== 'string') return

      const msg = event.data as unknown as IframeMessage
      if (msg.kind === 'ready') {
        iframeWindow.postMessage(
          {
            kind: 'init',
            library: libraryPathRef.current
          },
          QUIET_IFRAME_ORIGIN
        )
        return
      }

      if (msg.kind === 'library_loaded') {
        clearPendingSwitch()
        setLoadError(null)
        return
      }

      if (msg.kind === 'library_load_failed') {
        const detail = typeof msg.error === 'string' && msg.error.trim() ? msg.error.trim() : 'Failed to load library'
        if (pendingSwitchRef.current) {
          rollbackPendingSwitch(detail)
        } else {
          setSwitchingLibrary(false)
          setLoadError(detail)
        }
        return
      }

      if (msg.kind === 'pick_folders') {
        if (typeof msg.reqId !== 'string') return
        const reqId = msg.reqId
        if (pickingFoldersRef.current || pendingSwitchRef.current) {
          iframeWindow.postMessage(
            { kind: 'pick_folders_result', reqId, canceled: true, paths: [], switched: false },
            QUIET_IFRAME_ORIGIN
          )
          return
        }
        pickingFoldersRef.current = true
        void (async () => {
          const previousLibrary = libraryPathRef.current
          try {
            const picked = await ipcApi.request('quiet_md.pick_folders', {
              ...(previousLibrary ? { defaultPath: previousLibrary } : {})
            })
            if (picked.canceled || picked.paths.length === 0) {
              iframeRef.current?.contentWindow?.postMessage(
                { kind: 'pick_folders_result', reqId, canceled: true, paths: [], switched: false },
                QUIET_IFRAME_ORIGIN
              )
              return
            }
            const nextDir = picked.paths[0]
            setSwitchingLibrary(true)
            setLoadError(null)
            const switched = await withTimeout(
              ipcApi.request('quiet_md.set_library', { libraryPath: nextDir }),
              SWITCH_SET_LIBRARY_TIMEOUT_MS,
              `Switching library timed out after ${SWITCH_SET_LIBRARY_TIMEOUT_MS}ms`
            )
            libraryPathRef.current = switched.libraryPath
            setLoadError(null)
            setConflict(null)
            setSaveUi({ state: 'idle' })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'pick_folders_result',
                reqId,
                canceled: false,
                paths: picked.paths,
                switched: true
              },
              QUIET_IFRAME_ORIGIN
            )
            if (previousLibrary && previousLibrary !== switched.libraryPath) {
              const timer = setTimeout(() => {
                rollbackPendingSwitch(`Loading switched library timed out after ${SWITCH_IFRAME_LOAD_TIMEOUT_MS}ms`)
              }, SWITCH_IFRAME_LOAD_TIMEOUT_MS)
              pendingSwitchRef.current = {
                previousLibrary,
                targetLibrary: switched.libraryPath,
                timer
              }
            } else {
              setSwitchingLibrary(false)
            }
            setLibraryPath(switched.libraryPath)
            setIframeRev((r) => r + 1)
          } catch (error: unknown) {
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to pick or switch Quiet library folder', { error: message })
            setSwitchingLibrary(false)
            setLoadError(message)
            iframeRef.current?.contentWindow?.postMessage(
              { kind: 'pick_folders_result', reqId, canceled: true, paths: [], switched: false },
              QUIET_IFRAME_ORIGIN
            )
          } finally {
            pickingFoldersRef.current = false
          }
        })()
        return
      }

      if (msg.kind === 'pick_import') {
        if (typeof msg.reqId !== 'string') return
        if (
          msg.importKind !== 'markdown' &&
          msg.importKind !== 'folder' &&
          msg.importKind !== 'docxml' &&
          msg.importKind !== 'siyuan'
        ) {
          return
        }
        const reqId = msg.reqId
        const importKind = msg.importKind
        const parent = typeof msg.parent === 'string' && msg.parent.trim().length > 0 ? msg.parent.trim() : undefined
        if (importingRef.current) {
          iframeWindow.postMessage(
            { kind: 'pick_import_result', reqId, canceled: true, ok: false, importedCount: 0, reloaded: false },
            QUIET_IFRAME_ORIGIN
          )
          return
        }
        importingRef.current = true
        void (async () => {
          try {
            const picked = await ipcApi.request('quiet_md.pick_import_paths', {
              kind: importKind,
              ...(libraryPathRef.current ? { defaultPath: libraryPathRef.current } : {})
            })
            if (picked.canceled || picked.paths.length === 0) {
              iframeRef.current?.contentWindow?.postMessage(
                { kind: 'pick_import_result', reqId, canceled: true, ok: false, importedCount: 0, reloaded: false },
                QUIET_IFRAME_ORIGIN
              )
              return
            }
            const library = libraryPathRef.current
            const opId = `cherry-import-${Date.now()}-${++opSeqRef.current}`
            setSaveUi({ state: 'saving' })
            const imported = await ipcApi.request('quiet_md.import_paths', {
              library,
              paths: picked.paths,
              importKind,
              ...(parent ? { parent } : {}),
              opId
            })
            setLoadError(null)
            setSaveUi({ state: 'saved' })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'pick_import_result',
                reqId,
                canceled: false,
                ok: true,
                importedCount: imported.importedCount,
                reloaded: true
              },
              QUIET_IFRAME_ORIGIN
            )
            setIframeRev((r) => r + 1)
          } catch (error: unknown) {
            const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to import files into Quiet library', { importKind, code, message })
            setSaveUi({ state: 'failed', code, detail: message })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'pick_import_result',
                reqId,
                canceled: false,
                ok: false,
                importedCount: 0,
                reloaded: false,
                code,
                error: message
              },
              QUIET_IFRAME_ORIGIN
            )
          } finally {
            importingRef.current = false
          }
        })()
        return
      }

      if (msg.kind === 'pick_asset') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string') return
        if (msg.assetKind !== 'image' && msg.assetKind !== 'file') return
        const reqId = msg.reqId
        const docId = msg.id
        const assetKind = msg.assetKind
        let expectedSha256 =
          typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
        if (pickingAssetRef.current) {
          iframeWindow.postMessage({ kind: 'pick_asset_result', reqId, canceled: true, ok: false }, QUIET_IFRAME_ORIGIN)
          return
        }
        pickingAssetRef.current = true
        void (async () => {
          try {
            const picked = await ipcApi.request('quiet_md.pick_asset_paths', {
              kind: assetKind,
              ...(libraryPathRef.current ? { defaultPath: libraryPathRef.current } : {})
            })
            if (picked.canceled || picked.paths.length === 0) {
              iframeRef.current?.contentWindow?.postMessage(
                { kind: 'pick_asset_result', reqId, canceled: true, ok: false },
                QUIET_IFRAME_ORIGIN
              )
              return
            }
            const library = libraryPathRef.current
            setSaveUi({ state: 'saving' })
            const importedAssets: Array<{
              assetPath: string
              assetRel: string
              docRelAsset?: string
              assetSha256: string
              reference: string
              deduplicated: boolean
            }> = []
            let lastDocPath = ''
            let lastDocSha256 = expectedSha256 ?? ''
            for (const sourcePath of picked.paths) {
              const opId = `cherry-asset-${Date.now()}-${++opSeqRef.current}`
              const result = await ipcApi.request('quiet_md.import_asset', {
                library,
                id: docId,
                sourcePath,
                expectedSha256,
                opId
              })
              importedAssets.push({
                assetPath: result.assetPath,
                assetRel: result.assetRel,
                ...(result.docRelAsset ? { docRelAsset: result.docRelAsset } : {}),
                assetSha256: result.assetSha256,
                reference: result.reference,
                deduplicated: result.deduplicated
              })
              lastDocPath = result.docPath
              if (result.docSha256) {
                lastDocSha256 = result.docSha256
                expectedSha256 = result.docSha256
              }
            }
            const updatedDoc = await ipcApi.request('quiet_md.read_doc', { library, id: docId })
            setSaveUi({ state: 'saved', sha256: updatedDoc.sha256 || lastDocSha256 })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'pick_asset_result',
                reqId,
                canceled: false,
                ok: true,
                id: docId,
                assets: importedAssets,
                docPath: updatedDoc.path || lastDocPath,
                docSha256: updatedDoc.sha256 || lastDocSha256,
                docBody: updatedDoc.body,
                docTitle: updatedDoc.title,
                docKind: updatedDoc.kind
              },
              QUIET_IFRAME_ORIGIN
            )
          } catch (error: unknown) {
            const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to pick/import quiet.md asset via sidecar', { id: docId, assetKind, code, message })
            setSaveUi({ state: 'failed', code, detail: message })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'pick_asset_result',
                reqId,
                canceled: false,
                ok: false,
                code,
                error: message
              },
              QUIET_IFRAME_ORIGIN
            )
          } finally {
            pickingAssetRef.current = false
          }
        })()
        return
      }

      if (msg.kind === 'read_doc') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string') return
        const reqId = msg.reqId
        const docId = msg.id
        const library = libraryPathRef.current
        void ipcApi
          .request('quiet_md.read_doc', { library, id: docId })
          .then((doc) => {
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'read_doc_result',
                reqId,
                ok: true,
                id: doc.id,
                path: doc.path,
                sha256: doc.sha256,
                title: doc.title,
                kindName: doc.kind,
                body: doc.body
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => {
            const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to read quiet.md document via sidecar', { id: docId, code, message })
            iframeRef.current?.contentWindow?.postMessage(
              { kind: 'read_doc_result', reqId, ok: false, code, error: message },
              QUIET_IFRAME_ORIGIN
            )
          })
        return
      }

      if (msg.kind === 'save_status') {
        if (msg.status === 'idle') {
          setSaveUi({ state: 'idle' })
        } else if (msg.status === 'saving') {
          setSaveUi({ state: 'saving' })
        } else if (msg.status === 'failed') {
          setSaveUi((prev) =>
            prev.state === 'failed'
              ? prev
              : { state: 'failed', detail: typeof msg.detail === 'string' ? msg.detail : '' }
          )
        }
        return
      }

      const postTreeError = (reqId: string, op: string, id: string, error: unknown): void => {
        const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
        const message = error instanceof Error ? error.message : String(error)
        logger.error(`Failed quiet.md tree op (${op}) via sidecar`, { id, code, message })
        setSaveUi({ state: 'failed', code, detail: message })
        iframeRef.current?.contentWindow?.postMessage(
          { kind: 'tree_result', reqId, op, ok: false, code, error: message },
          QUIET_IFRAME_ORIGIN
        )
      }

      if (msg.kind === 'create_folder') {
        if (typeof msg.reqId !== 'string' || typeof msg.title !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-mkdir-${Date.now()}-${++opSeqRef.current}`
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.create_folder', {
            library,
            ...(typeof msg.id === 'string' && msg.id.trim().length > 0 ? { id: msg.id.trim() } : {}),
            title: msg.title,
            ...(typeof msg.parent === 'string' && msg.parent.trim().length > 0 ? { parent: msg.parent.trim() } : {}),
            opId
          })
          .then((result) => {
            setSaveUi({ state: 'saved' })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'tree_result',
                reqId,
                op: 'create_folder',
                ok: true,
                id: result.id,
                path: result.path,
                ...(result.rel ? { rel: result.rel } : {})
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => postTreeError(reqId, 'create_folder', msg.id ?? msg.title, error))
        return
      }

      if (msg.kind === 'rename') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string' || typeof msg.title !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-rename-${Date.now()}-${++opSeqRef.current}`
        const expectedSha256 =
          typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.rename', { library, id: msg.id, title: msg.title, expectedSha256, opId })
          .then((result) => {
            setSaveUi({ state: 'saved', sha256: result.sha256 })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'tree_result',
                reqId,
                op: 'rename',
                ok: true,
                id: result.id,
                path: result.path,
                ...(result.rel ? { rel: result.rel } : {}),
                sha256: result.sha256,
                rewrittenDocs: result.rewrittenDocs
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => postTreeError(reqId, 'rename', msg.id, error))
        return
      }

      if (msg.kind === 'move') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-move-${Date.now()}-${++opSeqRef.current}`
        const expectedSha256 =
          typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.move', {
            library,
            id: msg.id,
            parent: typeof msg.parent === 'string' ? msg.parent : null,
            expectedSha256,
            opId
          })
          .then((result) => {
            setSaveUi({ state: 'saved', sha256: result.sha256 })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'tree_result',
                reqId,
                op: 'move',
                ok: true,
                id: result.id,
                path: result.path,
                ...(result.rel ? { rel: result.rel } : {}),
                sha256: result.sha256,
                rewrittenDocs: result.rewrittenDocs
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => postTreeError(reqId, 'move', msg.id, error))
        return
      }

      if (msg.kind === 'delete') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-delete-${Date.now()}-${++opSeqRef.current}`
        const expectedSha256 =
          typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.delete', { library, id: msg.id, expectedSha256, opId })
          .then((result) => {
            setSaveUi({ state: 'saved' })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'tree_result',
                reqId,
                op: 'delete',
                ok: true,
                id: result.id,
                path: result.path,
                trashed: result.trashed
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => postTreeError(reqId, 'delete', msg.id, error))
        return
      }

      if (msg.kind === 'duplicate') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-dup-${Date.now()}-${++opSeqRef.current}`
        const title = typeof msg.title === 'string' && msg.title.trim().length > 0 ? msg.title.trim() : undefined
        const destId = typeof msg.destId === 'string' && msg.destId.trim().length > 0 ? msg.destId.trim() : undefined
        const parent =
          msg.parent === null
            ? null
            : typeof msg.parent === 'string' && msg.parent.trim().length > 0
              ? msg.parent.trim()
              : undefined
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.duplicate', {
            library,
            id: msg.id,
            ...(title ? { title } : {}),
            ...(parent !== undefined ? { parent } : {}),
            ...(destId ? { destId } : {}),
            opId
          })
          .then((result) => {
            setSaveUi({ state: 'saved', sha256: result.sha256 })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'tree_result',
                reqId,
                op: 'duplicate',
                ok: true,
                id: result.id,
                path: result.path,
                ...(result.rel ? { rel: result.rel } : {}),
                sha256: result.sha256,
                ...(result.title ? { title: result.title } : {}),
                ...(result.kind ? { kindName: result.kind } : {}),
                ...(result.copiedItems ? { copiedItems: result.copiedItems } : {}),
                ...(result.rewrittenDocs ? { rewrittenDocs: result.rewrittenDocs } : {})
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => postTreeError(reqId, 'duplicate', msg.id, error))
        return
      }

      if (msg.kind === 'import_asset') {
        if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string' || typeof msg.sourcePath !== 'string') return
        const reqId = msg.reqId
        const library = libraryPathRef.current
        const opId = `cherry-asset-${Date.now()}-${++opSeqRef.current}`
        const expectedSha256 =
          typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
        setSaveUi({ state: 'saving' })
        void ipcApi
          .request('quiet_md.import_asset', {
            library,
            id: msg.id,
            sourcePath: msg.sourcePath,
            ...(typeof msg.filename === 'string' ? { filename: msg.filename } : {}),
            ...(typeof msg.alt === 'string' && msg.alt.trim().length > 0 ? { alt: msg.alt.trim() } : {}),
            expectedSha256,
            opId
          })
          .then((result) => {
            setSaveUi({ state: 'saved', sha256: result.docSha256 })
            iframeRef.current?.contentWindow?.postMessage(
              {
                kind: 'asset_result',
                reqId,
                ok: true,
                id: result.id,
                path: result.assetPath,
                assetPath: result.assetPath,
                assetRel: result.assetRel,
                docRelAsset: result.docRelAsset,
                assetSha256: result.assetSha256,
                docPath: result.docPath,
                docSha256: result.docSha256,
                reference: result.reference,
                deduplicated: result.deduplicated
              },
              QUIET_IFRAME_ORIGIN
            )
          })
          .catch((error: unknown) => {
            const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to import quiet.md asset via sidecar', { id: msg.id, code, message })
            setSaveUi({ state: 'failed', code, detail: message })
            iframeRef.current?.contentWindow?.postMessage(
              { kind: 'asset_result', reqId, ok: false, code, error: message },
              QUIET_IFRAME_ORIGIN
            )
          })
        return
      }

      if (msg.kind !== 'save') return
      if (typeof msg.reqId !== 'string' || typeof msg.id !== 'string' || typeof msg.body !== 'string') return

      const reqId = msg.reqId
      const docId = msg.id
      const body = msg.body
      const title = typeof msg.title === 'string' && msg.title.trim().length > 0 ? msg.title.trim() : undefined
      const parent = typeof msg.parent === 'string' && msg.parent.trim().length > 0 ? msg.parent.trim() : undefined
      const docKind = msg.docKind === 'md' || msg.docKind === 'doc' || msg.docKind === 'board' ? msg.docKind : undefined
      const expectedSha256 =
        typeof msg.expectedSha === 'string' && msg.expectedSha.trim().length > 0 ? msg.expectedSha.trim() : undefined
      const library = libraryPathRef.current
      if (typeof msg.library === 'string' && msg.library.trim().length > 0 && msg.library.trim() !== library) {
        logger.warn('Dropped stale save message from previous Quiet library', {
          docId,
          msgLibrary: msg.library,
          activeLibrary: library
        })
        iframeWindow.postMessage(
          {
            kind: 'save_result',
            reqId,
            ok: false,
            code: 'LIBRARY_SWITCHED',
            error: 'Library switched before save completed'
          },
          QUIET_IFRAME_ORIGIN
        )
        return
      }
      const opId = `cherry-save-${Date.now()}-${++opSeqRef.current}`

      setSaveUi({ state: 'saving' })

      void ipcApi
        .request('quiet_md.save_doc', {
          library,
          id: docId,
          ...(title ? { title } : {}),
          ...(parent ? { parent } : {}),
          ...(docKind ? { kind: docKind } : {}),
          body,
          expectedSha256,
          opId
        })
        .then((result) => {
          setConflict((prev) => (prev?.docId === docId ? null : prev))
          setSaveUi({ state: 'saved', sha256: result.sha256 })
          logger.info('Saved quiet.md document via sidecar', {
            id: docId,
            path: result.path,
            sha256: result.sha256
          })
          iframeRef.current?.contentWindow?.postMessage(
            {
              kind: 'save_result',
              reqId,
              ok: true,
              sha256: result.sha256,
              path: result.path,
              ...(result.rel ? { rel: result.rel } : {})
            },
            QUIET_IFRAME_ORIGIN
          )
        })
        .catch((error: unknown) => {
          const code = error instanceof IpcError ? error.code : 'UNKNOWN_ERROR'
          const message = error instanceof Error ? error.message : String(error)
          logger.error('Failed to save quiet.md document via sidecar', {
            id: docId,
            code,
            message
          })
          setSaveUi({ state: 'failed', code, detail: message })
          if (code === 'CONFLICT_MODIFIED') {
            setConflict({
              docId,
              body,
              ...(title ? { title } : {}),
              ...(parent ? { parent } : {}),
              ...(docKind ? { docKind } : {}),
              detail: message,
              busyAction: null,
              actionError: null
            })
          }
          iframeRef.current?.contentWindow?.postMessage(
            {
              kind: 'save_result',
              reqId,
              ok: false,
              code,
              error: message
            },
            QUIET_IFRAME_ORIGIN
          )
        })
    }

    window.addEventListener('message', handleMessage)
    return () => {
      window.removeEventListener('message', handleMessage)
      if (pendingSwitchRef.current) {
        clearTimeout(pendingSwitchRef.current.timer)
        pendingSwitchRef.current = null
      }
    }
  }, [])

  const handleConflictSaveCopy = async (): Promise<void> => {
    if (!conflict || conflict.busyAction) return
    const library = libraryPathRef.current
    if (!library) return

    setConflict((prev) => (prev ? { ...prev, busyAction: 'save_copy', actionError: null } : prev))
    const baseTitle = conflict.title?.trim() || 'Untitled'
    const copyId = makeUuid()
    const attemptCreate = async (candidateTitle: string) =>
      ipcApi.request('quiet_md.save_doc', {
        library,
        id: copyId,
        title: candidateTitle,
        ...(conflict.parent ? { parent: conflict.parent } : {}),
        ...(conflict.docKind ? { kind: conflict.docKind } : {}),
        body: conflict.body,
        opId: `cherry-conflict-copy-${Date.now()}-${++opSeqRef.current}`
      })

    try {
      let result: Awaited<ReturnType<typeof attemptCreate>>
      try {
        result = await attemptCreate(`${baseTitle} 冲突副本`)
      } catch (err: unknown) {
        if (err instanceof IpcError && err.code === 'CONFLICT_EXISTS') {
          const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19)
          result = await attemptCreate(`${baseTitle} 冲突副本 ${stamp}`)
        } else {
          throw err
        }
      }
      const savedRel = result.rel ?? result.path
      iframeRef.current?.contentWindow?.postMessage(
        {
          kind: 'adopt_copy',
          id: copyId,
          path: result.path,
          ...(result.rel ? { rel: result.rel } : {}),
          sha256: result.sha256,
          body: conflict.body,
          ...(conflict.parent ? { parent: conflict.parent } : {})
        },
        QUIET_IFRAME_ORIGIN
      )
      setConflict((prev) =>
        prev
          ? {
              ...prev,
              busyAction: null,
              copySavedRel: savedRel,
              actionError: null
            }
          : prev
      )
      logger.info('Saved conflict draft as copy via sidecar', {
        docId: conflict.docId,
        copyId,
        path: result.path,
        sha256: result.sha256
      })
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error)
      logger.error('Failed to save conflict draft as copy', { docId: conflict.docId, error: message })
      setConflict((prev) => (prev ? { ...prev, busyAction: null, actionError: message } : prev))
    }
  }

  const handleConflictReloadDisk = async (): Promise<void> => {
    if (!conflict || conflict.busyAction) return
    const library = libraryPathRef.current
    if (!library) return

    setConflict((prev) => (prev ? { ...prev, busyAction: 'reload', actionError: null } : prev))
    try {
      const diskDoc = await ipcApi.request('quiet_md.read_doc', {
        library,
        id: conflict.docId
      })
      iframeRef.current?.contentWindow?.postMessage(
        {
          kind: 'reload_doc',
          id: conflict.docId,
          path: diskDoc.path,
          sha256: diskDoc.sha256,
          title: diskDoc.title,
          kindName: diskDoc.kind,
          body: diskDoc.body
        },
        QUIET_IFRAME_ORIGIN
      )
      setConflict(null)
      setSaveUi({ state: 'idle', sha256: diskDoc.sha256 })
      logger.info('Reloaded disk version after conflict', {
        docId: conflict.docId,
        path: diskDoc.path,
        sha256: diskDoc.sha256
      })
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error)
      logger.error('Failed to reload disk version after conflict', { docId: conflict.docId, error: message })
      setConflict((prev) => (prev ? { ...prev, busyAction: null, actionError: message } : prev))
    }
  }

  const handleConflictKeepDraft = (): void => {
    setConflict(null)
    setSaveUi({ state: 'idle' })
  }

  const errorMessage = (): string | null => {
    if (loadError) {
      return t('quiet_md.load_failed', { detail: loadError })
    }
    if (saveUi.state === 'failed') {
      if (conflict && saveUi.code === 'CONFLICT_MODIFIED') {
        return null
      }
      if (saveUi.code === 'CONFLICT_MODIFIED' || saveUi.code === 'CONFLICT_EXISTS') {
        return t('quiet_md.save_status.conflict', { detail: saveUi.detail ?? '' })
      }
      return t('quiet_md.save_status.failed', { detail: saveUi.detail ?? '' })
    }
    return null
  }

  const activeError = errorMessage()

  const dismissError = (): void => {
    setLoadError(null)
    if (saveUi.state === 'failed') {
      setSaveUi({ state: 'idle' })
    }
  }

  return (
    <div
      className="relative flex h-full w-full flex-col overflow-hidden bg-background"
      data-save-code={saveUi.code ?? ''}
      data-save-sha={saveUi.sha256 ?? ''}
      data-save-status={saveUi.state}
      data-sidecar-pid={sidecarPid ?? ''}
      data-switching={switchingLibrary ? 'true' : 'false'}
      data-ui="quiet-md.view">
      {conflict && (
        <div
          className="z-30 flex flex-wrap items-center justify-between gap-3 border-b border-amber-500/40 bg-amber-500/10 px-4 py-2.5 text-xs text-foreground"
          data-conflict-doc={conflict.docId}
          data-ui="quiet-md.conflict-banner"
          role="alert">
          <div className="flex min-w-0 flex-1 items-start gap-2">
            <AlertTriangle className="mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400" />
            <div className="min-w-0 flex-1">
              <div className="font-medium text-foreground">{t('quiet_md.conflict.title')}</div>
              <div className="text-muted-foreground">{t('quiet_md.conflict.description')}</div>
              {conflict.copySavedRel && (
                <div
                  className="mt-1 font-medium text-emerald-700 dark:text-emerald-400"
                  data-ui="quiet-md.conflict-copy-saved">
                  {t('quiet_md.conflict.copy_saved', { path: conflict.copySavedRel })}
                </div>
              )}
              {conflict.actionError && (
                <div className="mt-1 text-destructive" data-ui="quiet-md.conflict-action-error">
                  {conflict.actionError}
                </div>
              )}
            </div>
          </div>
          <div className="flex shrink-0 flex-wrap items-center gap-2">
            <Button
              data-ui="quiet-md.conflict-save-copy"
              disabled={conflict.busyAction !== null && conflict.busyAction !== undefined}
              onClick={() => void handleConflictSaveCopy()}
              size="sm"
              type="button"
              variant="default">
              {t('quiet_md.conflict.save_copy')}
            </Button>
            <Button
              data-ui="quiet-md.conflict-reload"
              disabled={conflict.busyAction !== null && conflict.busyAction !== undefined}
              onClick={() => void handleConflictReloadDisk()}
              size="sm"
              type="button"
              variant="destructive">
              {t('quiet_md.conflict.reload_disk')}
            </Button>
            <Button
              data-ui="quiet-md.conflict-keep-draft"
              disabled={conflict.busyAction !== null && conflict.busyAction !== undefined}
              onClick={handleConflictKeepDraft}
              size="sm"
              type="button"
              variant="outline">
              {t('quiet_md.conflict.keep_draft')}
            </Button>
          </div>
        </div>
      )}
      {libraryPath && (
        <iframe
          key={`${libraryPath}:${iframeRev}`}
          ref={iframeRef}
          allow="clipboard-read; clipboard-write"
          className="min-h-0 w-full flex-1 border-0"
          data-ui="quiet-md.iframe"
          sandbox="allow-scripts allow-same-origin"
          src={buildIframeSrc(libraryPath, iframeRev)}
          title={t('quiet_md.title')}
        />
      )}
      {switchingLibrary && (
        <div
          aria-live="polite"
          className="pointer-events-none absolute inset-0 z-20 flex items-center justify-center bg-background/60 backdrop-blur-[1px]"
          data-ui="quiet-md.switching-indicator"
          role="status">
          <div className="flex items-center gap-2 rounded-md border border-border bg-background px-3.5 py-2 text-xs font-medium text-foreground shadow-sm">
            <Loader2 className="size-3.5 animate-spin text-muted-foreground" />
            <span>{t('quiet_md.switching_library')}</span>
          </div>
        </div>
      )}
      {activeError && (
        <div
          className="absolute right-3 bottom-3 z-20 flex max-w-md items-center gap-2 rounded-md border border-destructive/30 bg-background/95 px-3 py-2 text-xs text-destructive shadow-md backdrop-blur-sm"
          data-save-code={saveUi.code ?? ''}
          data-save-status={saveUi.state}
          data-ui="quiet-md.error-notice"
          role="alert">
          <span className="min-w-0 flex-1 break-words">{activeError}</span>
          <button
            aria-label={t('common.close')}
            className="shrink-0 rounded p-0.5 text-destructive/70 hover:bg-destructive/10 hover:text-destructive"
            onClick={dismissError}
            type="button">
            <X className="size-3.5" />
          </button>
        </div>
      )}
    </div>
  )
}

export default QuietMdPage
