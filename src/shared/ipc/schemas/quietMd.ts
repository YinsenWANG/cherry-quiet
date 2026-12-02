import * as z from 'zod'

import { defineRoute } from '../define'

const saveDocInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  title: z.string().optional(),
  body: z.string(),
  parent: z.string().optional(),
  expectedSha256: z.string().optional(),
  opId: z.string().optional(),
  kind: z.enum(['md', 'doc', 'board']).optional()
})

const saveDocOutput = z.object({
  id: z.string(),
  path: z.string(),
  rel: z.string().optional(),
  sha256: z.string(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional()
})

const createFolderInput = z.object({
  library: z.string().min(1),
  id: z.string().optional(),
  title: z.string().min(1),
  parent: z.string().optional(),
  opId: z.string().optional()
})

const createFolderOutput = z.object({
  id: z.string(),
  path: z.string(),
  rel: z.string().optional(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional()
})

const renameEntryInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  title: z.string().min(1),
  expectedSha256: z.string().optional(),
  opId: z.string().optional()
})

const moveEntryInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  parent: z.string().nullable().optional(),
  expectedSha256: z.string().optional(),
  opId: z.string().optional()
})

const treeMutationOutput = z.object({
  id: z.string(),
  path: z.string(),
  rel: z.string().optional(),
  sha256: z.string(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional(),
  kind: z.string().optional(),
  rewrittenDocs: z.array(z.string()).optional()
})

const deleteEntryInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  expectedSha256: z.string().optional(),
  opId: z.string().optional()
})

const deleteEntryOutput = z.object({
  id: z.string(),
  path: z.string(),
  sha256: z.string(),
  trashed: z.boolean(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional()
})

const duplicateEntryInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  title: z.string().optional(),
  parent: z.string().nullable().optional(),
  destId: z.string().optional(),
  opId: z.string().optional()
})

const duplicateCompletedItemSchema = z.object({
  source_rel: z.string(),
  source_id: z.string(),
  dest_rel: z.string(),
  dest_id: z.string(),
  kind: z.string(),
  sha256: z.string().optional(),
  completed_at: z.string()
})

const duplicateEntryOutput = z.object({
  id: z.string(),
  path: z.string(),
  rel: z.string().optional(),
  sha256: z.string(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional(),
  title: z.string().optional(),
  kind: z.string().optional(),
  sourceId: z.string().optional(),
  resultRootId: z.string().optional(),
  copiedCount: z.number().optional(),
  copiedItems: z.array(duplicateCompletedItemSchema).optional(),
  rewrittenDocs: z.array(z.string()).optional()
})

const importAssetInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1),
  sourcePath: z.string().min(1),
  filename: z.string().optional(),
  alt: z.string().optional(),
  expectedSha256: z.string().optional(),
  opId: z.string().optional()
})

const importAssetOutput = z.object({
  id: z.string(),
  path: z.string(),
  assetPath: z.string(),
  assetRel: z.string(),
  docRelAsset: z.string().optional(),
  assetSha256: z.string(),
  docPath: z.string(),
  docSha256: z.string(),
  reference: z.string(),
  deduplicated: z.boolean(),
  opId: z.string().optional(),
  replayed: z.boolean().optional(),
  recovered: z.boolean().optional()
})

const recoverInput = z.object({
  library: z.string().min(1)
})

const recoveryItemSchema = z.object({
  op_id: z.string(),
  doc_id: z.string(),
  initial_state: z.string().optional(),
  action: z.string(),
  path: z.string().optional(),
  sha256: z.string().optional(),
  rewritten_docs: z.array(z.string()).optional(),
  asset_path: z.string().optional(),
  asset_rel: z.string().optional(),
  doc_rel_asset: z.string().optional(),
  asset_sha256: z.string().optional(),
  doc_path: z.string().optional(),
  doc_sha256: z.string().optional(),
  reference: z.string().optional(),
  deduplicated: z.boolean().optional(),
  result_root_id: z.string().optional(),
  source_id: z.string().optional(),
  copied_count: z.number().optional(),
  copied_items: z.array(duplicateCompletedItemSchema).optional(),
  code: z.string().optional(),
  message: z.string().optional()
})

const recoverOutput = z.object({
  ok: z.boolean(),
  library: z.string(),
  scanned: z.number(),
  recovered: z.number(),
  conflicts: z.number(),
  code: z.string().optional(),
  items: z.array(recoveryItemSchema)
})

const readDocInput = z.object({
  library: z.string().min(1),
  id: z.string().min(1)
})

const readDocOutput = z.object({
  id: z.string(),
  path: z.string(),
  sha256: z.string(),
  title: z.string(),
  kind: z.string(),
  body: z.string()
})

const pickFoldersInput = z.object({
  defaultPath: z.string().optional()
})

const pickFoldersOutput = z.object({
  canceled: z.boolean(),
  paths: z.array(z.string())
})

const pickImportKindSchema = z.enum(['markdown', 'folder', 'docxml', 'siyuan'])

const pickAssetKindSchema = z.enum(['image', 'file'])

const pickAssetPathsInput = z.object({
  kind: pickAssetKindSchema,
  defaultPath: z.string().optional()
})

const pickAssetPathsOutput = z.object({
  canceled: z.boolean(),
  paths: z.array(z.string())
})

const pickImportPathsInput = z.object({
  kind: pickImportKindSchema,
  defaultPath: z.string().optional()
})

const pickImportPathsOutput = z.object({
  canceled: z.boolean(),
  paths: z.array(z.string())
})

const importPathsInput = z.object({
  library: z.string().min(1),
  paths: z.array(z.string().min(1)).min(1),
  importKind: pickImportKindSchema,
  parent: z.string().optional(),
  opId: z.string().optional()
})

const importPathsOutput = z.object({
  id: z.string(),
  path: z.string(),
  rel: z.string().optional(),
  importedCount: z.number(),
  createdPaths: z.array(z.string()),
  failedCount: z.number().optional(),
  opId: z.string().optional()
})

const setLibraryInput = z.object({
  libraryPath: z.string().min(1)
})

const setLibraryOutput = z.object({
  libraryPath: z.string()
})

const statusOutput = z.object({
  alive: z.boolean(),
  pid: z.number().nullable(),
  binaryPath: z.string(),
  libraryPath: z.string().optional(),
  protocol: z.string(),
  handshakeVerified: z.boolean(),
  supportedOps: z.array(z.string()),
  startedAt: z.string().nullable(),
  lastError: z.string().nullable()
})

/**
 * Quiet.md sidecar IPC schemas (`quiet_md.*`).
 * Follows Cherry IpcApi dot-snake_case route naming enforced by `data-schema-key/valid-key`.
 */
export const quietMdRequestSchemas = {
  'quiet_md.save_doc': defineRoute({ input: saveDocInput, output: saveDocOutput }),
  'quiet_md.read_doc': defineRoute({ input: readDocInput, output: readDocOutput }),
  'quiet_md.create_folder': defineRoute({ input: createFolderInput, output: createFolderOutput }),
  'quiet_md.rename': defineRoute({ input: renameEntryInput, output: treeMutationOutput }),
  'quiet_md.move': defineRoute({ input: moveEntryInput, output: treeMutationOutput }),
  'quiet_md.delete': defineRoute({ input: deleteEntryInput, output: deleteEntryOutput }),
  'quiet_md.duplicate': defineRoute({ input: duplicateEntryInput, output: duplicateEntryOutput }),
  'quiet_md.import_asset': defineRoute({ input: importAssetInput, output: importAssetOutput }),
  'quiet_md.import_paths': defineRoute({ input: importPathsInput, output: importPathsOutput }),
  'quiet_md.recover': defineRoute({ input: recoverInput, output: recoverOutput }),
  'quiet_md.pick_folders': defineRoute({ input: pickFoldersInput.optional(), output: pickFoldersOutput }),
  'quiet_md.pick_import_paths': defineRoute({ input: pickImportPathsInput, output: pickImportPathsOutput }),
  'quiet_md.pick_asset_paths': defineRoute({ input: pickAssetPathsInput, output: pickAssetPathsOutput }),
  'quiet_md.set_library': defineRoute({ input: setLibraryInput, output: setLibraryOutput }),
  'quiet_md.status': defineRoute({ input: z.object({}).optional(), output: statusOutput })
}

export interface QuietMdSidecarRecoveredPayload {
  pid: number | null
  libraryPath: string
  reason: 'unexpected_exit' | 'on_demand' | 'retry_after_exit'
  scanned: number
  recovered: number
  conflicts: number
  items: Array<{
    op_id: string
    doc_id: string
    action: string
    path?: string
    sha256?: string
    code?: string
    message?: string
  }>
}

export type QuietMdEventSchemas = {
  'quiet_md.sidecar_recovered': QuietMdSidecarRecoveredPayload
}
