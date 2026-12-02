import { mkdirSync } from 'node:fs'
import path from 'node:path'

import { app } from 'electron'

const LIBRARY_ARG_PREFIX = '--quiet-library='

/**
 * 默认笔记库位置：用户的「文稿」目录下的 Cherry Quiet。
 *
 * 之前这里写死成 /tmp/quiet-m1/cherry-lib —— 那是开发环境的临时路径，
 * 打包后在别人机器上不存在，导致 live-library.qmdb 打包失败、界面报 404。
 */
export function defaultQuietLibraryDir(): string {
  return path.join(app.getPath('documents'), 'Cherry Quiet')
}

/** 确保默认库目录存在；不存在就建一个空库。 */
export function ensureQuietLibraryDir(dir: string): string {
  mkdirSync(dir, { recursive: true })
  return dir
}

/**
 * Resolves the real disk directory backing Quiet.md hosted mode.
 * Precedence: `--quiet-library=<dir>` CLI flag > `CHERRY_QUIET_LIBRARY` env > default `/tmp/quiet-m1/cherry-lib`.
 */
export function resolveQuietLibraryDir(
  argv: readonly string[] = process.argv,
  env: NodeJS.ProcessEnv = process.env
): string {
  const arg = argv.find((entry) => entry.startsWith(LIBRARY_ARG_PREFIX))
  if (arg) {
    const value = arg.slice(LIBRARY_ARG_PREFIX.length).trim()
    if (value) return path.resolve(value)
  }
  const envDir = env.CHERRY_QUIET_LIBRARY?.trim()
  if (envDir) return path.resolve(envDir)
  return defaultQuietLibraryDir()
}
