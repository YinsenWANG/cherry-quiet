import { render, waitFor } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import { IpcError } from '@shared/ipc/errors/IpcError'

const { requestMock } = vi.hoisted(() => ({
  requestMock: vi.fn()
}))

vi.mock('@renderer/ipc', () => ({
  ipcApi: {
    request: requestMock,
    on: vi.fn()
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

describe('QuietMdPage postMessage <-> quiet_md.save_doc bridge', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return {
          alive: true,
          pid: 1234,
          binaryPath: '/app/quiet-sidecar',
          libraryPath: '/tmp/quiet-m1/cherry-lib',
          protocol: 'ndjson-v1',
          handshakeVerified: true,
          supportedOps: ['create', 'save', 'read', 'recover'],
          startedAt: '2026-12-02T00:00:00.000Z',
          lastError: null
        }
      }
      throw new Error(`Unexpected route ${route}`)
    })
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

  it('forwards valid save requests to quiet_md.save_doc and posts back sha256 receipt', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return {
          alive: true,
          pid: 1234,
          binaryPath: '/app/quiet-sidecar',
          libraryPath: '/tmp/quiet-m1/cherry-lib',
          protocol: 'ndjson-v1',
          handshakeVerified: true,
          supportedOps: ['create', 'save', 'read', 'recover'],
          startedAt: '2026-12-02T00:00:00.000Z',
          lastError: null
        }
      }
      if (route === 'quiet_md.save_doc') {
        return {
          id: 'doc-1',
          path: '/tmp/quiet-m1/cherry-lib/Note.md',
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
          path: '/tmp/quiet-m1/cherry-lib/Note.md'
        },
        QUIET_IFRAME_ORIGIN
      )
    })

    expect(requestMock).toHaveBeenCalledWith(
      'quiet_md.save_doc',
      expect.objectContaining({
        library: '/tmp/quiet-m1/cherry-lib',
        id: 'doc-1',
        body: 'updated body\n',
        expectedSha256: 'oldsha256hex'
      })
    )

    const statusEl = container.querySelector('[data-ui="quiet-md.save-status"]')
    expect(statusEl?.getAttribute('data-save-status')).toBe('saved')
  })

  it('propagates CONFLICT_MODIFIED and SIDECAR_NOT_RUNNING errors without showing saved', async () => {
    const errors = [
      new IpcError('CONFLICT_MODIFIED', 'sha256 mismatch'),
      new IpcError('SIDECAR_NOT_RUNNING', 'sidecar process exited')
    ]
    let call = 0
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return {
          alive: true,
          pid: 1234,
          binaryPath: '/app/quiet-sidecar',
          libraryPath: '/tmp/quiet-m1/cherry-lib',
          protocol: 'ndjson-v1',
          handshakeVerified: true,
          supportedOps: ['create', 'save', 'read', 'recover'],
          startedAt: '2026-12-02T00:00:00.000Z',
          lastError: null
        }
      }
      if (route === 'quiet_md.save_doc') {
        throw errors[call++]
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

    // Conflict
    dispatchIframeMessage(iframe, QUIET_IFRAME_ORIGIN, {
      kind: 'save',
      reqId: 'wsave-conflict',
      id: 'doc-1',
      body: 'conflicting edit\n',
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

    const statusEl = container.querySelector('[data-ui="quiet-md.save-status"]')
    expect(statusEl?.getAttribute('data-save-status')).toBe('failed')
    expect(statusEl?.getAttribute('data-save-code')).toBe('CONFLICT_MODIFIED')

    // Sidecar down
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

    expect(statusEl?.getAttribute('data-save-status')).toBe('failed')
    expect(statusEl?.getAttribute('data-save-code')).toBe('SIDECAR_NOT_RUNNING')
  })

  it('forwards tree ops (rename) and propagates UNSUPPORTED_TABLE_OP without showing saved', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return {
          alive: true,
          pid: 1234,
          binaryPath: '/app/quiet-sidecar',
          libraryPath: '/tmp/quiet-m1/cherry-lib',
          protocol: 'ndjson-v1',
          handshakeVerified: true,
          supportedOps: ['create', 'create_folder', 'save', 'read', 'rename', 'move', 'delete', 'recover'],
          startedAt: '2026-12-02T00:00:00.000Z',
          lastError: null
        }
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

    const statusEl = container.querySelector('[data-ui="quiet-md.save-status"]')
    expect(statusEl?.getAttribute('data-save-status')).toBe('failed')
    expect(statusEl?.getAttribute('data-save-code')).toBe('UNSUPPORTED_TABLE_OP')
  })

  it('forwards import_asset requests and surfaces ASSET_TOO_LARGE failures to the iframe', async () => {
    requestMock.mockImplementation(async (route: string) => {
      if (route === 'quiet_md.status') {
        return {
          alive: true,
          pid: 1234,
          binaryPath: '/app/quiet-sidecar',
          libraryPath: '/tmp/quiet-m1/cherry-lib',
          protocol: 'ndjson-v1',
          handshakeVerified: true,
          supportedOps: [
            'create',
            'create_folder',
            'save',
            'read',
            'rename',
            'move',
            'delete',
            'import_asset',
            'recover'
          ],
          startedAt: '2026-12-02T00:00:00.000Z',
          lastError: null
        }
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

    const statusEl = container.querySelector('[data-ui="quiet-md.save-status"]')
    expect(statusEl?.getAttribute('data-save-status')).toBe('failed')
    expect(statusEl?.getAttribute('data-save-code')).toBe('ASSET_TOO_LARGE')
  })
})
