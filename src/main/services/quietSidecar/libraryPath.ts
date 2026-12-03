import fs, { mkdirSync } from 'node:fs'
import path from 'node:path'

import { app } from 'electron'

const LIBRARY_ARG_PREFIX = '--quiet-library='

interface PersistedQuietLibraryState {
  libraryPath?: unknown
}

/**
 * Default Quiet library directory under the user's Documents folder (`Cherry Quiet`).
 */
export function defaultQuietLibraryDir(documentsDir?: string): string {
  const baseDir = documentsDir?.trim() || app.getPath('documents')
  return path.join(baseDir, 'Cherry Quiet')
}

/** Ensures the target library directory exists, creating it recursively when missing. */
export function ensureQuietLibraryDir(dir: string): string {
  mkdirSync(dir, { recursive: true })
  return dir
}

/**
 * Reads the persisted Quiet library path from disk if the file is valid and
 * still points to an existing directory; otherwise returns `undefined`.
 */
export function readPersistedQuietLibraryDir(stateFilePath: string): string | undefined {
  try {
    const raw = fs.readFileSync(stateFilePath, 'utf8')
    const parsed = JSON.parse(raw) as PersistedQuietLibraryState
    if (typeof parsed.libraryPath !== 'string' || !parsed.libraryPath.trim()) {
      return undefined
    }
    const resolved = path.resolve(parsed.libraryPath.trim())
    if (!fs.statSync(resolved).isDirectory()) {
      return undefined
    }
    return resolved
  } catch {
    return undefined
  }
}

/** Atomically persists the selected Quiet library path to `stateFilePath`. */
export function writePersistedQuietLibraryDir(stateFilePath: string, libraryPath: string): void {
  const dir = path.dirname(stateFilePath)
  mkdirSync(dir, { recursive: true })
  const tmpPath = `${stateFilePath}.${process.pid}.${Date.now()}.tmp`
  const payload = `${JSON.stringify({ libraryPath: path.resolve(libraryPath) }, null, 2)}\n`
  fs.writeFileSync(tmpPath, payload, 'utf8')
  fs.renameSync(tmpPath, stateFilePath)
}

/** Async atomic persistence for runtime library switches so main thread stays non-blocking. */
export async function writePersistedQuietLibraryDirAsync(stateFilePath: string, libraryPath: string): Promise<void> {
  const dir = path.dirname(stateFilePath)
  await fs.promises.mkdir(dir, { recursive: true })
  const tmpPath = `${stateFilePath}.${process.pid}.${Date.now()}.tmp`
  const payload = `${JSON.stringify({ libraryPath: path.resolve(libraryPath) }, null, 2)}\n`
  await fs.promises.writeFile(tmpPath, payload, 'utf8')
  await fs.promises.rename(tmpPath, stateFilePath)
}

/**
 * Resolves the real disk directory backing Quiet.md hosted mode.
 * Precedence: `--quiet-library=<dir>` CLI flag > `CHERRY_QUIET_LIBRARY` env > persisted user selection > `~/Documents/Cherry Quiet`.
 */
export function resolveQuietLibraryDir(
  argv: readonly string[] = process.argv,
  env: NodeJS.ProcessEnv = process.env,
  persistedDir?: string,
  documentsDir?: string
): string {
  const arg = argv.find((entry) => entry.startsWith(LIBRARY_ARG_PREFIX))
  if (arg) {
    const value = arg.slice(LIBRARY_ARG_PREFIX.length).trim()
    if (value) return path.resolve(value)
  }
  const envDir = env.CHERRY_QUIET_LIBRARY?.trim()
  if (envDir) return path.resolve(envDir)
  if (persistedDir?.trim()) return path.resolve(persistedDir.trim())
  return defaultQuietLibraryDir(documentsDir)
}
