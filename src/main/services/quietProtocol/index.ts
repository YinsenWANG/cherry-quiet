/**
 * Read-only static bundle protocol (`cherry-quiet://app/`) for embedded quiet.md WASM runtime.
 */
export {
  getQuietMimeType,
  handleQuietProtocolRequest,
  QUIET_PROTOCOL_HOST,
  QUIET_SUBPAGE_CSP,
  QuietProtocolService
} from './QuietProtocolService'
export { CHERRY_QUIET_SCHEME, CHERRY_QUIET_SCHEME_DECLARATION } from './registerSchemes'
