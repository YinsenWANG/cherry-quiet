import { X } from 'lucide-react'
import { type FC, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'

import { loggerService } from '@logger'
import { ipcApi } from '@renderer/ipc'
import { IpcError } from '@shared/ipc/errors/IpcError'

const logger = loggerService.withContext('QuietMdPage')

export const QUIET_IFRAME_ORIGIN = 'cherry-quiet://app'

type SaveState = 'idle' | 'saving' | 'saved' | 'failed'

interface SaveUiState {
  state: SaveState
  code?: string
  detail?: string
  sha256?: string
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

interface IframeImportAssetMessage {
  kind: 'import_asset'
  reqId: string
  id: string
  sourcePath: string
  filename?: string
  alt?: string
  expectedSha?: string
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
  | IframeImportAssetMessage
  | IframePickFoldersMessage
  | IframePickImportMessage
  | IframeReadyMessage
  | IframeSaveStatusMessage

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

const QuietMdPage: FC = () => {
  const { t } = useTranslation()
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const libraryPathRef = useRef<string>('')
  const opSeqRef = useRef(0)
  const pickingFoldersRef = useRef(false)
  const importingRef = useRef(false)

  const [libraryPath, setLibraryPath] = useState<string | null>(null)
  const [iframeRev, setIframeRev] = useState(0)
  const [saveUi, setSaveUi] = useState<SaveUiState>({ state: 'idle' })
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

      if (msg.kind === 'pick_folders') {
        if (typeof msg.reqId !== 'string') return
        const reqId = msg.reqId
        if (pickingFoldersRef.current) {
          iframeWindow.postMessage(
            { kind: 'pick_folders_result', reqId, canceled: true, paths: [], switched: false },
            QUIET_IFRAME_ORIGIN
          )
          return
        }
        pickingFoldersRef.current = true
        void (async () => {
          try {
            const picked = await ipcApi.request('quiet_md.pick_folders', {
              ...(libraryPathRef.current ? { defaultPath: libraryPathRef.current } : {})
            })
            if (picked.canceled || picked.paths.length === 0) {
              iframeRef.current?.contentWindow?.postMessage(
                { kind: 'pick_folders_result', reqId, canceled: true, paths: [], switched: false },
                QUIET_IFRAME_ORIGIN
              )
              return
            }
            const nextDir = picked.paths[0]
            const switched = await ipcApi.request('quiet_md.set_library', { libraryPath: nextDir })
            libraryPathRef.current = switched.libraryPath
            setLoadError(null)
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
            setLibraryPath(switched.libraryPath)
            setIframeRev((r) => r + 1)
          } catch (error: unknown) {
            const message = error instanceof Error ? error.message : String(error)
            logger.error('Failed to pick or switch Quiet library folder', { error: message })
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
    }
  }, [])

  const errorMessage = (): string | null => {
    if (loadError) {
      return t('quiet_md.load_failed', { detail: loadError })
    }
    if (saveUi.state === 'failed') {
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
      data-ui="quiet-md.view">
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
