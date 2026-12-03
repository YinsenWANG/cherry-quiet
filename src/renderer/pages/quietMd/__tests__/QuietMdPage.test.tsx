import { fireEvent, render, waitFor } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import { IpcError } from '@shared/ipc/errors/IpcError'

const { requestMock, onMock, eventHandlers } = vi.hoisted(() => ({
  requestMock: vi.fn(),
  onMock: vi.fn(),
  eventHandlers: new Map<string, (payload: unknown) => void>()
}))

vi.mock('@renderer/ipc', () => ({
  ipcApi: {
    request: requestMock,
    on: onMock
  }
}))

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, string>) =>
      opts?.detail ? `${key}:${opts.detail}` : opts?.path ? `${key}:${opts.path}` : key
  })
}))

import QuietMdPage, { QUIET_IFRAME_ORIGIN } from '../QuietMdPage'

function dispatchIframeMessage(iframe: HTMLIFrameElement, origin: string, data: unknown): void {
  const event = new MessageEvent('message', {
    origin,
    data,
    source: iframe.contentWindow
  })
  window.dispatchEvent(event)
}

function makeStatus(libraryPath = '/Users/tester/Documents/LibA') {
  return {
    alive: true,
    pid: 1234,
    binaryPath: '/app/quiet-sidecar',
    libraryPath,
    protocol: 'ndjson-v1',
    handshakeVerified: true,
    supportedOps: ['create', 'create_folder', 'save', 'read', 'rename', 'move', 'delete', 'import_asset', 'recover'],
    startedAt: '2026-12-02T00:00:00.000Z',
    lastError: null
  }
}

describe('QuietMdPage hosted bridge and UI', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    eventHandlers.clear()
    onMock.mockImplementation((event: string, cb: (payload: unknown) => void) => {
      eventHandlers.set(event, cb)
      return () => {
        eventHandlers.delete(event)
      }
    })
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus()
      }
      throw new Error(`Unexpected route ${route}`)
    })
  })

  it('renders no top path banner and hides error notice while healthy', async () => {
    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })

    expect(iframe.src).toContain('mode=hosted')
    expect(container.querySelector('[data-ui="quiet-md.banner"]')).toBeNull()
    expect(container.querySelector('[data-ui="quiet-md.library-path"]')).toBeNull()
    expect(container.querySelector('[data-ui="quiet-md.error-notice"]')).toBeNull()
    expect(container.textContent).not.toContain('/Users/tester/Documents/LibA')
  })

  it('rejects postMessage from origins other than cherry-quiet://app', async () => {
    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })

    dispatchIframeMessage(iframe, 'https://evil.example', {
      kind: 'save',
      reqId: 'wsave-evil',
      id: 'doc-1',
      body: 'malicious',
      expectedSha: 'abc'
    })

    await new Promise((r) => setTimeout(r, 20))
    expect(requestMock).not.toHaveBeenCalledWith('quiet_md.save_doc', expect.anything())
  })

  it('switches library and reloads iframe when pick_folders selects a folder', async () => {
    requestMock.mockImplementation(async (route: string, input?: Record<string, unknown>) => {
      if (route === 'quiet_md.status') {
        return makeStatus('/tmp/lib-a')
      }
      if (route === 'quiet_md.pick_folders') {
        return { canceled: false, paths: ['/tmp/lib-b'] }
      }
      if (route === 'quiet_md.set_library') {
        return { libraryPath: String(input?.libraryPath ?? '') }
      }
      if (route === 'quiet_md.save_doc') {
        return { id: 'doc-b', path: '/tmp/lib-b/B.md', sha256: 'sha-b-1' }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const initialIframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    expect(initialIframe.src).toContain(encodeURIComponent('/tmp/lib-a'))

    const initialPostMessageSpy = vi.spyOn(initialIframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(initialIframe, QUIET_IFRAME_ORIGIN, {
      kind: 'pick_folders',
      reqId: 'wpick-1'
    })

    await waitFor(() => {
      expect(requestMock).toHaveBeenCalledWith('quiet_md.pick_folders', { defaultPath: '/tmp/lib-a' })
      expect(requestMock).toHaveBeenCalledWith('quiet_md.set_library', { libraryPath: '/tmp/lib-b' })
    })

    expect(initialPostMessageSpy).toHaveBeenCalledWith(
      {
        kind: 'pick_folders_result',
        reqId: 'wpick-1',
        canceled: false,
        paths: ['/tmp/lib-b'],
        switched: true
      },
      QUIET_IFRAME_ORIGIN
    )

    const reloadedIframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      expect(el?.src).toContain(encodeURIComponent('/tmp/lib-b'))
      return el as HTMLIFrameElement
    })

    expect(container.querySelector('[data-ui="quiet-md.error-notice"]')).toBeNull()
    expect(container.textContent).not.toContain('/tmp/lib-b')

    // Subsequent saves after switch must target the new library.
    dispatchIframeMessage(reloadedIframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-after-switch',
      id: 'doc-b',
      body: 'edited in lib-b\n',
      expectedSha: 'old-b'
    })

    await waitFor(() => {
      expect(requestMock).toHaveBeenCalledWith(
        'quiet_md.save_doc',
        expect.objectContaining({
          library: '/tmp/lib-b',
          id: 'doc-b',
          body: 'edited in lib-b\n'
        })
      )
    })
  })

  it('keeps library unchanged and shows no error when pick_folders is canceled', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus('/tmp/lib-a')
      }
      if (route === 'quiet_md.pick_folders') {
        return { canceled: true, paths: [] }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const originalSrc = iframe.src
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'pick_folders',
      reqId: 'wpick-cancel'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'pick_folders_result',
          reqId: 'wpick-cancel',
          canceled: true,
          paths: [],
          switched: false
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    expect(requestMock).not.toHaveBeenCalledWith('quiet_md.set_library', expect.anything())
    expect((container.querySelector('iframe') as HTMLIFrameElement).src).toBe(originalSrc)
    expect(container.querySelector('[data-ui="quiet-md.error-notice"]')).toBeNull()
  })

  it('forwards valid save requests to quiet_md.save_doc and posts back sha256 receipt', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus('/Users/tester/Documents/LibA')
      }
      if (route === 'quiet_md.save_doc') {
        return {
          id: 'doc-1',
          path: '/Users/tester/Documents/LibA/Note.md',
          sha256: 'newsha256hex'
        }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })

    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-1',
      id: 'doc-1',
      body: 'updated body\n',
      expectedSha: 'oldsha256hex'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'save_result',
          reqId: 'wsave-1',
          ok: true,
          sha256: 'newsha256hex',
          path: '/Users/tester/Documents/LibA/Note.md'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    expect(requestMock).toHaveBeenCalledWith(
      'quiet_md.save_doc',
      expect.objectContaining({
        library: '/Users/tester/Documents/LibA',
        id: 'doc-1',
        body: 'updated body\n',
        expectedSha256: 'oldsha256hex'
      })
    )

    const rootEl = container.querySelector('[data-ui="quiet-md.view"]')
    expect(rootEl?.getAttribute('data-save-status')).toBe('saved')
    expect(container.querySelector('[data-ui="quiet-md.error-notice"]')).toBeNull()
  })

  it('renders conflict banner with Save Copy, Reload Disk, and Keep Draft actions on CONFLICT_MODIFIED and shows error notice for SIDECAR_NOT_RUNNING', async () => {
    let saveCall = 0
    requestMock.mockImplementation(async (route: string, input?: Record<string, unknown>) => {
      if (route === 'quiet_md.status') {
        return makeStatus()
      }
      if (route === 'quiet_md.save_doc') {
        saveCall += 1
        if (saveCall === 1) {
          throw new IpcError('CONFLICT_MODIFIED', 'sha256 mismatch')
        }
        if (input && !input.expectedSha256) {
          return {
            id: String(input.id),
            path: '/Users/tester/Documents/LibA/Note 冲突副本.md',
            rel: 'Note 冲突副本.md',
            sha256: 'copysha256'
          }
        }
        throw new IpcError('SIDECAR_NOT_RUNNING', 'sidecar process exited')
      }
      if (route === 'quiet_md.read_doc') {
        return {
          id: 'doc-1',
          path: '/Users/tester/Documents/LibA/Note.md',
          sha256: 'disk-v2-sha',
          title: 'Note',
          kind: 'md',
          body: '# Note\n\nDisk V2\n'
        }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-conflict',
      id: 'doc-1',
      title: 'Note',
      docKind: 'md',
      body: '# Note\n\nLocal draft\n',
      expectedSha: 'stale-sha'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'save_result',
          reqId: 'wsave-conflict',
          ok: false,
          code: 'CONFLICT_MODIFIED',
          error: 'sha256 mismatch'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    const banner = container.querySelector('[data-ui="quiet-md.conflict-banner"]')
    expect(banner).not.toBeNull()
    const saveCopyBtn = container.querySelector('[data-ui="quiet-md.conflict-save-copy"]') as HTMLButtonElement
    const reloadBtn = container.querySelector('[data-ui="quiet-md.conflict-reload"]') as HTMLButtonElement
    const keepBtn = container.querySelector('[data-ui="quiet-md.conflict-keep-draft"]') as HTMLButtonElement
    expect(saveCopyBtn).not.toBeNull()
    expect(reloadBtn).not.toBeNull()
    expect(keepBtn).not.toBeNull()

    // 1. Click "Save as Copy" -> writes real copy via sidecar (no expectedSha256) and posts adopt_copy
    fireEvent.click(saveCopyBtn)
    await waitFor(() => {
      expect(container.querySelector('[data-ui="quiet-md.conflict-copy-saved"]')).not.toBeNull()
    })
    expect(postMessageSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: 'adopt_copy',
        rel: 'Note 冲突副本.md',
        sha256: 'copysha256',
        body: '# Note\n\nLocal draft\n'
      }),
      QUIET_IFRAME_ORIGIN
    )

    // 2. Click "Reload Disk Version" -> calls quiet_md.read_doc and posts reload_doc, dismissing banner
    fireEvent.click(reloadBtn)
    await waitFor(() => {
      expect(container.querySelector('[data-ui="quiet-md.conflict-banner"]')).toBeNull()
    })
    expect(postMessageSpy).toHaveBeenCalledWith(
      {
        kind: 'reload_doc',
        id: 'doc-1',
        path: '/Users/tester/Documents/LibA/Note.md',
        sha256: 'disk-v2-sha',
        title: 'Note',
        kindName: 'md',
        body: '# Note\n\nDisk V2\n'
      },
      QUIET_IFRAME_ORIGIN
    )

    // 3. Non-conflict failure still surfaces floating error notice
    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-down',
      id: 'doc-1',
      body: 'edit while sidecar down\n',
      expectedSha: 'sha'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'save_result',
          reqId: 'wsave-down',
          ok: false,
          code: 'SIDECAR_NOT_RUNNING',
          error: 'sidecar process exited'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    const notice2 = container.querySelector('[data-ui="quiet-md.error-notice"]')
    expect(notice2?.getAttribute('data-save-status')).toBe('failed')
    expect(notice2?.getAttribute('data-save-code')).toBe('SIDECAR_NOT_RUNNING')
  })

  it('bridges duplicate, pick_asset, and sidecar_recovered events without unmounting the iframe', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus('/tmp/lib-a')
      }
      if (route === 'quiet_md.duplicate') {
        return {
          id: 'dup-id-1',
          path: '/tmp/lib-a/Note 副本.md',
          rel: 'Note 副本.md',
          sha256: 'dupsha'
        }
      }
      if (route === 'quiet_md.pick_asset_paths') {
        return { canceled: false, paths: ['/tmp/ext/pic.png'] }
      }
      if (route === 'quiet_md.import_asset') {
        return {
          id: 'doc-1',
          path: '/tmp/lib-a/.assets/abc-pic.png',
          assetPath: '/tmp/lib-a/.assets/abc-pic.png',
          assetRel: '.assets/abc-pic.png',
          docRelAsset: '.assets/abc-pic.png',
          assetSha256: 'assetsha',
          docPath: '/tmp/lib-a/Note.md',
          docSha256: 'docsha-after-asset',
          reference: '![pic.png](.assets/abc-pic.png)',
          deduplicated: false
        }
      }
      if (route === 'quiet_md.read_doc') {
        return {
          id: 'doc-1',
          path: '/tmp/lib-a/Note.md',
          sha256: 'docsha-after-asset',
          title: 'Note',
          kind: 'md',
          body: '# Note\n\n![pic.png](.assets/abc-pic.png)\n'
        }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const initialSrc = iframe.src
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    // Duplicate bridge
    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'duplicate',
      reqId: 'wdup-1',
      id: 'doc-1',
      title: 'Note 副本',
      destId: 'dup-id-1'
    })
    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        expect.objectContaining({
          kind: 'tree_result',
          reqId: 'wdup-1',
          op: 'duplicate',
          ok: true,
          id: 'dup-id-1',
          rel: 'Note 副本.md'
        }),
        QUIET_IFRAME_ORIGIN
      )
    })

    // Pick asset bridge
    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'pick_asset',
      reqId: 'wasset-1',
      id: 'doc-1',
      assetKind: 'image',
      expectedSha: 'oldsha'
    })
    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        expect.objectContaining({
          kind: 'pick_asset_result',
          reqId: 'wasset-1',
          canceled: false,
          ok: true,
          docSha256: 'docsha-after-asset',
          docBody: '# Note\n\n![pic.png](.assets/abc-pic.png)\n'
        }),
        QUIET_IFRAME_ORIGIN
      )
    })

    // Sidecar recovered broadcast forwards to iframe without reloading iframe
    const recoveredCb = eventHandlers.get('quiet_md.sidecar_recovered')
    expect(recoveredCb).toBeDefined()
    recoveredCb?.({
      pid: 9999,
      libraryPath: '/tmp/lib-a',
      reason: 'unexpected_exit',
      scanned: 1,
      recovered: 1,
      conflicts: 0,
      items: [{ op_id: 'op-1', doc_id: 'doc-1', action: 'committed', sha256: 'recsha' }]
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        expect.objectContaining({
          kind: 'sidecar_recovered',
          pid: 9999,
          recovered: 1
        }),
        QUIET_IFRAME_ORIGIN
      )
    })
    expect((container.querySelector('iframe') as HTMLIFrameElement).src).toBe(initialSrc)
  })

  it('forwards tree ops (rename) and propagates UNSUPPORTED_TABLE_OP without showing saved', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus()
      }
      if (route === 'quiet_md.rename') {
        throw new IpcError('UNSUPPORTED_TABLE_OP', 'referenced by Books.sqlite')
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'rename',
      reqId: 'wren-1',
      id: 'doc-linked',
      title: 'Blocked',
      expectedSha: 'abc123'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'tree_result',
          reqId: 'wren-1',
          op: 'rename',
          ok: false,
          code: 'UNSUPPORTED_TABLE_OP',
          error: 'referenced by Books.sqlite'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    const notice = container.querySelector('[data-ui="quiet-md.error-notice"]')
    expect(notice?.getAttribute('data-save-status')).toBe('failed')
    expect(notice?.getAttribute('data-save-code')).toBe('UNSUPPORTED_TABLE_OP')
  })

  it('forwards import_asset requests and surfaces ASSET_TOO_LARGE failures to the iframe', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus()
      }
      if (route === 'quiet_md.import_asset') {
        throw new IpcError('ASSET_TOO_LARGE', 'asset exceeds 100 MiB')
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'import_asset',
      reqId: 'wimp-1',
      id: 'doc-1',
      sourcePath: '/tmp/huge.bin'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'asset_result',
          reqId: 'wimp-1',
          ok: false,
          code: 'ASSET_TOO_LARGE',
          error: 'asset exceeds 100 MiB'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    const notice = container.querySelector('[data-ui="quiet-md.error-notice"]')
    expect(notice?.getAttribute('data-save-status')).toBe('failed')
    expect(notice?.getAttribute('data-save-code')).toBe('ASSET_TOO_LARGE')
  })

  it('bridges pick_import through native dialog + sidecar import_paths and reloads iframe on success', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return makeStatus()
      }
      if (route === 'quiet_md.pick_import_paths') {
        return { canceled: false, paths: ['/tmp/ext/Imported.md'] }
      }
      if (route === 'quiet_md.import_paths') {
        return {
          id: 'doc-imp-1',
          path: '/Users/tester/Documents/LibA/Imported.md',
          rel: 'Imported.md',
          importedCount: 1,
          createdPaths: ['/Users/tester/Documents/LibA/Imported.md']
        }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const iframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })
    const initialSrc = iframe.getAttribute('src')
    const postMessageSpy = vi.spyOn(iframe.contentWindow as Window, 'postMessage')

    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'pick_import',
      reqId: 'wimp-md-1',
      importKind: 'markdown'
    })

    await waitFor(() => {
      expect(postMessageSpy).toHaveBeenCalledWith(
        {
          kind: 'pick_import_result',
          reqId: 'wimp-md-1',
          canceled: false,
          ok: true,
          importedCount: 1,
          reloaded: true
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    await waitFor(() => {
      const nextIframe = container.querySelector('iframe')
      expect(nextIframe?.getAttribute('src')).not.toBe(initialSrc)
      expect(nextIframe?.getAttribute('src')).toContain('rev=1')
    })
  })

  it('shows switching progress, rolls back on library_load_failed, and rejects stale cross-library saves', async () => {
    requestMock.mockImplementation(async (route: string, input?: Record<string, unknown>) => {
      if (route === 'quiet_md.status') {
        return makeStatus('/tmp/lib-a')
      }
      if (route === 'quiet_md.pick_folders') {
        return { canceled: false, paths: ['/tmp/lib-b'] }
      }
      if (route === 'quiet_md.set_library') {
        return { libraryPath: String(input?.libraryPath ?? '') }
      }
      throw new Error(`Unexpected route ${route}`)
    })

    const { container } = render(<QuietMdPage />)
    const initialIframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el).not.toBeNull()
      return el as HTMLIFrameElement
    })

    dispatchIframeMessage(initialIframe, QUIET_IFRAME_ORIGIN, {
      kind: 'pick_folders',
      reqId: 'wpick-rollback'
    })

    const switchedIframe = await waitFor(() => {
      const el = container.querySelector('iframe')
      expect(el?.getAttribute('src')).toContain(encodeURIComponent('/tmp/lib-b'))
      return el as HTMLIFrameElement
    })

    // Switching indicator is visible until the new iframe signals library_loaded or fails
    expect(container.querySelector('[data-ui="quiet-md.switching-indicator"]')).not.toBeNull()

    // A stale save explicitly tagged with /tmp/lib-a must be rejected instead of writing to /tmp/lib-b
    const switchedPostSpy = vi.spyOn(switchedIframe.contentWindow as Window, 'postMessage')
    dispatchIframeMessage(switchedIframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-stale',
      id: 'doc-a',
      body: 'stale draft',
      library: '/tmp/lib-a'
    })
    expect(switchedPostSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: 'save_result',
        reqId: 'wsave-stale',
        ok: false,
        code: 'LIBRARY_SWITCHED'
      }),
      QUIET_IFRAME_ORIGIN
    )
    expect(requestMock).not.toHaveBeenCalledWith('quiet_md.save_doc', expect.anything())

    // Simulate the switched iframe failing to load live-library.qmdb -> rolls back to /tmp/lib-a
    dispatchIframeMessage(switchedIframe, QUIET_IFRAME_ORIGIN, {
      kind: 'library_load_failed',
      library: '/tmp/lib-b',
      error: 'live-library.qmdb: HTTP 500'
    })

    await waitFor(() => {
      expect(requestMock).toHaveBeenCalledWith('quiet_md.set_library', { libraryPath: '/tmp/lib-a' })
      expect(container.querySelector('iframe')?.getAttribute('src')).toContain(encodeURIComponent('/tmp/lib-a'))
      expect(container.querySelector('[data-ui="quiet-md.switching-indicator"]')).toBeNull()
      expect(container.querySelector('[data-ui="quiet-md.error-notice"]')?.textContent).toContain(
        'live-library.qmdb: HTTP 500'
      )
    })
  })
})
