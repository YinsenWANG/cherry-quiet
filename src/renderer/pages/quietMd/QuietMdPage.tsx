import { type FC, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'

import { loggerService } from '@logger'
import { ipcApi } from '@renderer/ipc'
import { IpcError } from '@shared/ipc/errors/IpcError'

const logger = loggerService.withContext('QuietMdPage')

export const QUIET_IFRAME_ORIGIN = 'cherry-quiet://app'
const DEFAULT_QUIET_LIBRARY_PATH = '/tmp/quiet-m1/cherry-lib'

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
  | IframeReadyMessage
  | IframeSaveStatusMessage

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

function buildIframeSrc(libraryPath: string): string {
  const params = new URLSearchParams({
    mode: 'hosted',
    library: libraryPath
  })
  return `${QUIET_IFRAME_ORIGIN}/?${params.toString()}`
}

const QuietMdPage: FC = () => {
  const { t } = useTranslation()
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const libraryPathRef = useRef<string>(DEFAULT_QUIET_LIBRARY_PATH)
  const opSeqRef = useRef(0)

  const [libraryPath, setLibraryPath] = useState<string | null>(null)
  const [saveUi, setSaveUi] = useState<SaveUiState>({ state: 'idle' })

  useEffect(() => {
    let active = true
    void ipcApi
      .request('quiet_md.status', {})
      .then((status) => {
        if (!active) return
        const resolved = status.libraryPath?.trim() || DEFAULT_QUIET_LIBRARY_PATH
        libraryPathRef.current = resolved
        setLibraryPath(resolved)
        if (!status.alive) {
          logger.warn('Quiet sidecar is not alive when opening QuietMdPage', {
            lastError: status.lastError
          })
        }
      })
      .catch((error: unknown) => {
        if (!active) return
        logger.warn('Failed to fetch quiet_md.status; falling back to default library path', {
          error: error instanceof Error ? error.message : String(error)
        })
        libraryPathRef.current = DEFAULT_QUIET_LIBRARY_PATH
        setLibraryPath(DEFAULT_QUIET_LIBRARY_PATH)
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
              { kind: 'tree_result', reqId, op: 'create_folder', ok: true, id: result.id, path: result.path },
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
              path: result.path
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

  const renderSaveStatus = (): string => {
    switch (saveUi.state) {
      case 'saving':
        return t('quiet_md.save_status.saving')
      case 'saved':
        return t('quiet_md.save_status.saved')
      case 'failed':
        if (saveUi.code === 'CONFLICT_MODIFIED' || saveUi.code === 'CONFLICT_EXISTS') {
          return t('quiet_md.save_status.conflict', { detail: saveUi.detail ?? '' })
        }
        return t('quiet_md.save_status.failed', { detail: saveUi.detail ?? '' })
      default:
        return t('quiet_md.save_status.idle')
    }
  }

  return (
    <div className="flex h-full w-full flex-col overflow-hidden bg-background" data-ui="quiet-md.view">
      <div
        className="flex shrink-0 items-center justify-between gap-3 border-b border-border bg-muted/50 px-3 py-1.5 text-xs text-muted-foreground"
        data-ui="quiet-md.banner">
        <span className="truncate" data-ui="quiet-md.library-path">
          {t('quiet_md.library_banner', { path: libraryPath ?? DEFAULT_QUIET_LIBRARY_PATH })}
        </span>
        <span
          className={
            saveUi.state === 'failed'
              ? 'shrink-0 font-medium text-destructive'
              : saveUi.state === 'saved'
                ? 'shrink-0 text-emerald-600 dark:text-emerald-400'
                : 'shrink-0 text-muted-foreground'
          }
          data-save-code={saveUi.code ?? ''}
          data-save-sha={saveUi.sha256 ?? ''}
          data-save-status={saveUi.state}
          data-ui="quiet-md.save-status">
          {renderSaveStatus()}
        </span>
      </div>
      {libraryPath && (
        <iframe
          ref={iframeRef}
          allow="clipboard-read; clipboard-write"
          className="min-h-0 w-full flex-1 border-0"
          data-ui="quiet-md.iframe"
          sandbox="allow-scripts allow-same-origin"
          src={buildIframeSrc(libraryPath)}
          title={t('quiet_md.title')}
        />
      )}
    </div>
  )
}

export default QuietMdPage
