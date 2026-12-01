export const CHERRY_QUIET_SCHEME = 'cherry-quiet'

/**
 * Privileged-scheme declaration for the bundled quiet.md static web assets.
 * Composed with all other scheme declarations in `main.ts` and registered in one
 * `protocol.registerSchemesAsPrivileged` call before `app.whenReady()`.
 */
export const CHERRY_QUIET_SCHEME_DECLARATION = {
  scheme: CHERRY_QUIET_SCHEME,
  privileges: {
    standard: true,
    secure: true,
    supportFetchAPI: true,
    corsEnabled: true,
    stream: true
  }
} as const
