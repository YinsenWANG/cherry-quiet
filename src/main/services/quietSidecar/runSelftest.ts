import fs from 'node:fs'
import path from 'node:path'

import type { BrowserWindow } from 'electron'

import { application } from '@application'
import { loggerService } from '@logger'
import { WindowType } from '@main/core/window/types'

const logger = loggerService.withContext('QuietSidecarSelftest')

const SELFTEST_FLAG = '--quiet-sidecar-selftest'
const SELFTEST_LIB_PREFIX = '--quiet-sidecar-selftest-lib='
const DEFAULT_SELFTEST_LIB = '/tmp/quiet-m1/cherry-test-lib'
const WINDOW_READY_TIMEOUT_MS = 20_000

export function hasQuietSidecarSelftestFlag(argv: string[] = process.argv): boolean {
  return argv.includes(SELFTEST_FLAG)
}

function resolveSelftestLibrary(argv: string[] = process.argv): string {
  const arg = argv.find((entry) => entry.startsWith(SELFTEST_LIB_PREFIX))
  if (arg) {
    const value = arg.slice(SELFTEST_LIB_PREFIX.length).trim()
    if (value) return value
  }
  return DEFAULT_SELFTEST_LIB
}

async function waitForMainWindow(timeoutMs: number): Promise<BrowserWindow> {
  const existing = application.get('WindowManager').getWindowsByType(WindowType.Main)[0]
  if (existing && !existing.isDestroyed()) return existing

  return new Promise<BrowserWindow>((resolve, reject) => {
    const mainWindowService = application.get('MainWindowService')
    const timer = setTimeout(() => {
      disposable.dispose()
      reject(new Error(`Timed out waiting ${timeoutMs}ms for main window`))
    }, timeoutMs)
    const disposable = mainWindowService.onMainWindowCreated((win) => {
      clearTimeout(timer)
      disposable.dispose()
      resolve(win)
    })
  })
}

async function waitForRendererIpcBridge(win: BrowserWindow, timeoutMs: number): Promise<string> {
  const deadline = Date.now() + timeoutMs

  if (win.webContents.isLoadingMainFrame()) {
    await new Promise<void>((resolve, reject) => {
      const remaining = Math.max(100, deadline - Date.now())
      const timer = setTimeout(() => {
        win.webContents.removeListener('did-finish-load', onFinish)
        reject(new Error('Timed out waiting for main window did-finish-load'))
      }, remaining)
      const onFinish = () => {
        clearTimeout(timer)
        resolve()
      }
      win.webContents.once('did-finish-load', onFinish)
    })
  }

  while (Date.now() < deadline) {
    const ready = await win.webContents.executeJavaScript(
      'Boolean(window.api && window.api.ipcApi && typeof window.api.ipcApi.request === "function")',
      true
    )
    if (ready) return win.webContents.getURL()
    await new Promise((resolve) => setTimeout(resolve, 100))
  }

  throw new Error('Timed out waiting for window.api.ipcApi.request in main renderer')
}

/**
 * End-to-end selftest triggered only when `--quiet-sidecar-selftest` is passed.
 * Invokes `quiet_md.status`, `quiet_md.save_doc`, `quiet_md.read_doc`, and missing-id
 * error path from the real main-window renderer through IpcApi (`validateSender`),
 * prints a JSON report to stdout/logger, then gracefully quits the app.
 */
export async function runQuietSidecarSelftest(): Promise<void> {
  const library = resolveSelftestLibrary()
  const docId = `selftest-doc-${Date.now()}`
  const title = 'Cherry Sidecar Selftest'
  const body = '# Cherry Sidecar Selftest\n\nHello from Cherry Studio main-window IPC channel.\n'
  const opId = `op-${docId}`

  logger.info('Starting quiet sidecar selftest', { library, docId })

  let ok = false
  try {
    fs.mkdirSync(library, { recursive: true })
    const mainWindow = await waitForMainWindow(WINDOW_READY_TIMEOUT_MS)
    const senderUrl = await waitForRendererIpcBridge(mainWindow, WINDOW_READY_TIMEOUT_MS)

    const script = `
      (async () => {
        const lib = ${JSON.stringify(library)};
        const id = ${JSON.stringify(docId)};
        const title = ${JSON.stringify(title)};
        const body = ${JSON.stringify(body)};
        const opId = ${JSON.stringify(opId)};

        const status = await window.api.ipcApi.request('quiet_md.status', {});
        const created = await window.api.ipcApi.request('quiet_md.save_doc', {
          library: lib,
          id,
          title,
          body,
          opId
        });
        const readBack = await window.api.ipcApi.request('quiet_md.read_doc', {
          library: lib,
          id
        });
        const missing = await window.api.ipcApi.request('quiet_md.read_doc', {
          library: lib,
          id: 'nonexistent-selftest-id'
        });

        return { status, created, readBack, missing };
      })()
    `

    const ipcResults = await mainWindow.webContents.executeJavaScript(script, true)
    const diskEntries = fs.existsSync(library) ? fs.readdirSync(library) : []
    const createdPath = ipcResults?.created?.ok ? ipcResults.created.data?.path : null
    const diskContent = createdPath && fs.existsSync(createdPath) ? fs.readFileSync(createdPath, 'utf8') : null

    const bodyMatches =
      Boolean(ipcResults?.readBack?.ok) &&
      typeof ipcResults.readBack.data?.body === 'string' &&
      ipcResults.readBack.data.body.includes('Hello from Cherry Studio main-window IPC channel.')

    const notFoundMatches = ipcResults?.missing?.ok === false && ipcResults?.missing?.error?.code === 'NOT_FOUND'

    ok =
      Boolean(ipcResults?.status?.ok && ipcResults.status.data?.alive) &&
      Boolean(ipcResults?.created?.ok && createdPath && path.extname(createdPath) === '.md') &&
      bodyMatches &&
      notFoundMatches

    const report = {
      ok,
      senderUrl,
      library,
      docId,
      ipcResults,
      checks: {
        sidecarAlive: Boolean(ipcResults?.status?.ok && ipcResults.status.data?.alive),
        createdMdFile: Boolean(createdPath && fs.existsSync(createdPath) && createdPath.endsWith('.md')),
        readBackMatches: bodyMatches,
        missingReturnsNotFound: notFoundMatches,
        validateSenderBlocked:
          ipcResults?.status?.error?.code === 'FORBIDDEN_SENDER' ||
          ipcResults?.created?.error?.code === 'FORBIDDEN_SENDER'
      },
      diskEntries,
      diskContent
    }

    const line = `[QUIET_SIDECAR_SELFTEST_RESULT] ${JSON.stringify(report, null, 2)}`
    process.stdout.write(`${line}\n`)
    logger.info('Quiet sidecar selftest finished', { ok, checks: report.checks, createdPath })
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    process.stdout.write(`[QUIET_SIDECAR_SELFTEST_ERROR] ${message}\n`)
    logger.error('Quiet sidecar selftest failed', error as Error)
  } finally {
    if (!ok) {
      await application.shutdown()
      application.forceExit(1)
    } else {
      application.quit('system-shutdown')
    }
  }
}
