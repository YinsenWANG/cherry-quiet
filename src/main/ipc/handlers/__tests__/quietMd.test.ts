import { beforeEach, describe, expect, it, vi } from 'vitest'

import { IpcRouter } from '@main/ipc/IpcRouter'
import { QuietSidecarError } from '@main/services/quietSidecar'
import { IpcError, IpcErrorCode } from '@shared/ipc/errors/IpcError'
import { quietMdErrorCodes } from '@shared/ipc/errors/quietMd'
import { quietMdRequestSchemas } from '@shared/ipc/schemas/quietMd'

const { appGetMock, showOpenDialogMock, getFocusedWindowMock, getAllWindowsMock } = vi.hoisted(() => ({
  appGetMock: vi.fn(),
  showOpenDialogMock: vi.fn(),
  getFocusedWindowMock: vi.fn(),
  getAllWindowsMock: vi.fn(() => [])
}))

vi.mock('electron', () => ({
  BrowserWindow: {
    getFocusedWindow: getFocusedWindowMock,
    getAllWindows: getAllWindowsMock
  },
  dialog: {
    showOpenDialog: showOpenDialogMock
  }
}))

vi.mock('@main/i18n', () => ({
  t: (key: string) => key
}))

vi.mock('@application', () => ({ application: { get: appGetMock } }))

import { quietMdHandlers } from '../quietMd'

const sidecarService = {
  saveDoc: vi.fn(),
  readDoc: vi.fn(),
  createFolder: vi.fn(),
  renameEntry: vi.fn(),
  moveEntry: vi.fn(),
  deleteEntry: vi.fn(),
  duplicateEntry: vi.fn(),
  importAsset: vi.fn(),
  importPaths: vi.fn(),
  recoverLibrary: vi.fn(),
  setLibraryPath: vi.fn(),
  getStatus: vi.fn()
}

const router = new IpcRouter(quietMdRequestSchemas, quietMdHandlers)
const ctx = { senderId: 'main-win' }

beforeEach(() => {
  vi.clearAllMocks()
  appGetMock.mockReturnValue(sidecarService)
})

describe('quietMdHandlers', () => {
  it('propagates QuietSidecarError codes such as NOT_FOUND as IpcError', async () => {
    sidecarService.readDoc.mockRejectedValue(new QuietSidecarError('NOT_FOUND', 'doc missing', 'op-1'))

    await expect(
      router.dispatch('quiet_md.read_doc', { library: '/tmp/lib', id: 'missing' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.NOT_FOUND,
      message: 'doc missing',
      data: { opId: 'op-1' }
    })
    await expect(
      router.dispatch('quiet_md.read_doc', { library: '/tmp/lib', id: 'missing' }, ctx)
    ).rejects.toBeInstanceOf(IpcError)
  })

  it('accepts both {} and undefined for quiet_md.status and returns service status', async () => {
    const mockStatus = {
      alive: true,
      pid: 12345,
      binaryPath: '/app/quiet-sidecar',
      protocol: 'ndjson-v1',
      handshakeVerified: true,
      supportedOps: ['create', 'save', 'read', 'recover'],
      startedAt: '2026-12-02T01:00:00.000Z',
      lastError: null
    }
    sidecarService.getStatus.mockReturnValue(mockStatus)

    expect(await router.dispatch('quiet_md.status', {}, ctx)).toEqual(mockStatus)
    expect(await router.dispatch('quiet_md.status', undefined, ctx)).toEqual(mockStatus)
  })

  it('rejects empty library or id with VALIDATION_FAILED before calling sidecar', async () => {
    await expect(
      router.dispatch('quiet_md.save_doc', { library: '', id: 'doc-1', body: 'hi' }, ctx)
    ).rejects.toMatchObject({ code: IpcErrorCode.VALIDATION_FAILED })
    expect(sidecarService.saveDoc).not.toHaveBeenCalled()
  })

  it('propagates UNSUPPORTED_TABLE_OP and CONFLICT_EXISTS on tree ops as IpcError', async () => {
    sidecarService.renameEntry.mockRejectedValueOnce(
      new QuietSidecarError('UNSUPPORTED_TABLE_OP', 'referenced by Books.sqlite', 'op-tbl')
    )
    await expect(
      router.dispatch('quiet_md.rename', { library: '/tmp/lib', id: 'doc-1', title: 'New' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.UNSUPPORTED_TABLE_OP,
      data: { opId: 'op-tbl' }
    })

    sidecarService.moveEntry.mockRejectedValueOnce(new QuietSidecarError('CONFLICT_EXISTS', 'target already exists'))
    await expect(
      router.dispatch('quiet_md.move', { library: '/tmp/lib', id: 'doc-1', parent: 'fld-b' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.CONFLICT_EXISTS
    })
  })

  it('propagates ASSET_TOO_LARGE and INVALID_PATH on quiet_md.import_asset as IpcError', async () => {
    sidecarService.importAsset.mockRejectedValueOnce(
      new QuietSidecarError('ASSET_TOO_LARGE', 'asset exceeds 100 MiB', 'op-big')
    )
    await expect(
      router.dispatch('quiet_md.import_asset', { library: '/tmp/lib', id: 'doc-1', sourcePath: '/tmp/big.bin' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.ASSET_TOO_LARGE,
      data: { opId: 'op-big' }
    })

    sidecarService.importAsset.mockRejectedValueOnce(new QuietSidecarError('INVALID_PATH', 'path traversal forbidden'))
    await expect(
      router.dispatch(
        'quiet_md.import_asset',
        { library: '/tmp/lib', id: 'doc-1', sourcePath: '/tmp/a.png', filename: '../../etc/passwd' },
        ctx
      )
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.INVALID_PATH
    })
  })

  it('accepts kind="board" on quiet_md.save_doc and propagates INVALID_FORMAT / UNSUPPORTED_CONSTRUCT', async () => {
    sidecarService.saveDoc.mockResolvedValueOnce({
      id: 'board-1',
      path: '/tmp/lib/Diagram.excalidraw',
      sha256: 'abc123'
    })
    const res = await router.dispatch(
      'quiet_md.save_doc',
      { library: '/tmp/lib', id: 'board-1', title: 'Diagram', kind: 'board', body: '' },
      ctx
    )
    expect(res).toMatchObject({ path: '/tmp/lib/Diagram.excalidraw' })

    sidecarService.saveDoc.mockRejectedValueOnce(
      new QuietSidecarError('UNSUPPORTED_CONSTRUCT', 'unsupported element type', 'op-u')
    )
    await expect(
      router.dispatch('quiet_md.save_doc', { library: '/tmp/lib', id: 'board-1', body: '{}' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.UNSUPPORTED_CONSTRUCT,
      data: { opId: 'op-u' }
    })

    sidecarService.saveDoc.mockRejectedValueOnce(new QuietSidecarError('INVALID_FORMAT', 'malformed DocxXML'))
    await expect(
      router.dispatch('quiet_md.save_doc', { library: '/tmp/lib', id: 'xml-1', body: '<p>' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.INVALID_FORMAT
    })
  })

  it('routes quiet_md.duplicate and propagates CONFLICT_EXISTS / UNSUPPORTED_TABLE_OP', async () => {
    sidecarService.duplicateEntry.mockResolvedValueOnce({
      id: 'root-copy-id',
      path: '/tmp/lib/A copy',
      sha256: '',
      kind: 'folder',
      sourceId: 'folder-a',
      resultRootId: 'root-copy-id',
      copiedCount: 6,
      rewrittenDocs: ['A copy/doc1.md']
    })
    const res = await router.dispatch(
      'quiet_md.duplicate',
      { library: '/tmp/lib', id: 'folder-a', title: 'A copy', opId: 'op-dup-1' },
      ctx
    )
    expect(res).toMatchObject({ id: 'root-copy-id', copiedCount: 6, rewrittenDocs: ['A copy/doc1.md'] })

    sidecarService.duplicateEntry.mockRejectedValueOnce(
      new QuietSidecarError('UNSUPPORTED_TABLE_OP', 'folder contains .sqlite table', 'op-dup-tbl')
    )
    await expect(
      router.dispatch('quiet_md.duplicate', { library: '/tmp/lib', id: 'folder-a', title: 'A copy' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.UNSUPPORTED_TABLE_OP,
      data: { opId: 'op-dup-tbl' }
    })

    sidecarService.duplicateEntry.mockRejectedValueOnce(
      new QuietSidecarError('CONFLICT_EXISTS', 'duplicate target already exists')
    )
    await expect(
      router.dispatch('quiet_md.duplicate', { library: '/tmp/lib', id: 'folder-a', title: 'A copy' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.CONFLICT_EXISTS
    })
  })

  it('picks folders via Electron dialog and returns canceled cleanly when dismissed', async () => {
    showOpenDialogMock
      .mockResolvedValueOnce({ canceled: false, filePaths: ['/tmp/lib-b'] })
      .mockResolvedValueOnce({ canceled: true, filePaths: [] })

    const picked = await router.dispatch('quiet_md.pick_folders', { defaultPath: '/tmp/lib-a' }, ctx)
    expect(picked).toEqual({ canceled: false, paths: ['/tmp/lib-b'] })
    expect(showOpenDialogMock).toHaveBeenCalledWith(
      expect.objectContaining({
        defaultPath: '/tmp/lib-a',
        properties: expect.arrayContaining(['openDirectory', 'multiSelections'])
      })
    )

    const canceled = await router.dispatch('quiet_md.pick_folders', {}, ctx)
    expect(canceled).toEqual({ canceled: true, paths: [] })
  })

  it('switches active library via quiet_md.set_library and propagates INVALID_PATH', async () => {
    sidecarService.setLibraryPath.mockResolvedValueOnce('/tmp/lib-b')
    expect(await router.dispatch('quiet_md.set_library', { libraryPath: '/tmp/lib-b' }, ctx)).toEqual({
      libraryPath: '/tmp/lib-b'
    })

    sidecarService.setLibraryPath.mockRejectedValueOnce(
      new QuietSidecarError('INVALID_PATH', 'Library directory does not exist')
    )
    await expect(
      router.dispatch('quiet_md.set_library', { libraryPath: '/tmp/missing-dir' }, ctx)
    ).rejects.toMatchObject({
      code: quietMdErrorCodes.INVALID_PATH
    })
  })

  it('picks import paths with kind-specific dialog options and forwards quiet_md.import_paths', async () => {
    showOpenDialogMock
      .mockResolvedValueOnce({ canceled: false, filePaths: ['/tmp/ext/Note.md'] })
      .mockResolvedValueOnce({ canceled: true, filePaths: [] })

    const picked = await router.dispatch(
      'quiet_md.pick_import_paths',
      { kind: 'markdown', defaultPath: '/tmp/lib-a' },
      ctx
    )
    expect(picked).toEqual({ canceled: false, paths: ['/tmp/ext/Note.md'] })
    expect(showOpenDialogMock).toHaveBeenCalledWith(
      expect.objectContaining({
        defaultPath: '/tmp/lib-a',
        properties: expect.arrayContaining(['openFile', 'multiSelections'])
      })
    )

    const canceled = await router.dispatch('quiet_md.pick_import_paths', { kind: 'folder' }, ctx)
    expect(canceled).toEqual({ canceled: true, paths: [] })

    sidecarService.importPaths.mockResolvedValueOnce({
      id: 'doc-imp-1',
      path: '/tmp/lib-a/Note.md',
      rel: 'Note.md',
      importedCount: 1,
      createdPaths: ['/tmp/lib-a/Note.md']
    })
    const imported = await router.dispatch(
      'quiet_md.import_paths',
      { library: '/tmp/lib-a', paths: ['/tmp/ext/Note.md'], importKind: 'markdown' },
      ctx
    )
    expect(imported).toMatchObject({ importedCount: 1, rel: 'Note.md' })
  })

  it('picks image or general attachment files via quiet_md.pick_asset_paths', async () => {
    showOpenDialogMock
      .mockResolvedValueOnce({ canceled: false, filePaths: ['/tmp/ext/photo.png'] })
      .mockResolvedValueOnce({ canceled: true, filePaths: [] })

    const picked = await router.dispatch('quiet_md.pick_asset_paths', { kind: 'image', defaultPath: '/tmp/lib-a' }, ctx)
    expect(picked).toEqual({ canceled: false, paths: ['/tmp/ext/photo.png'] })
    expect(showOpenDialogMock).toHaveBeenCalledWith(
      expect.objectContaining({
        defaultPath: '/tmp/lib-a',
        properties: ['openFile']
      })
    )

    const canceled = await router.dispatch('quiet_md.pick_asset_paths', { kind: 'file' }, ctx)
    expect(canceled).toEqual({ canceled: true, paths: [] })
  })

  it('prevents nested open dialogs by immediately canceling concurrent picker requests', async () => {
    let resolveFirst!: (value: { canceled: boolean; filePaths: string[] }) => void
    showOpenDialogMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveFirst = resolve
        })
    )

    const firstPromise = router.dispatch('quiet_md.pick_folders', { defaultPath: '/tmp/lib-a' }, ctx)
    const secondResult = await router.dispatch('quiet_md.pick_folders', { defaultPath: '/tmp/lib-a' }, ctx)

    expect(secondResult).toEqual({ canceled: true, paths: [] })
    expect(showOpenDialogMock).toHaveBeenCalledTimes(1)

    resolveFirst({ canceled: false, filePaths: ['/tmp/lib-b'] })
    expect(await firstPromise).toEqual({ canceled: false, paths: ['/tmp/lib-b'] })
  })
})
