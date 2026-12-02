import { application } from '@application'
import { QuietSidecarError } from '@main/services/quietSidecar'
import { IpcError } from '@shared/ipc/errors/IpcError'
import type { quietMdRequestSchemas } from '@shared/ipc/schemas/quietMd'
import type { IpcHandlersFor } from '@shared/ipc/types'

function toIpcError(error: unknown): never {
  if (error instanceof QuietSidecarError) {
    throw new IpcError(error.code, error.message, error.opId ? { opId: error.opId } : undefined)
  }
  throw error
}

export const quietMdHandlers: IpcHandlersFor<typeof quietMdRequestSchemas> = {
  'quiet_md.save_doc': async (input) => {
    try {
      return await application.get('QuietSidecarService').saveDoc(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.read_doc': async (input) => {
    try {
      return await application.get('QuietSidecarService').readDoc(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.create_folder': async (input) => {
    try {
      return await application.get('QuietSidecarService').createFolder(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.rename': async (input) => {
    try {
      return await application.get('QuietSidecarService').renameEntry(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.move': async (input) => {
    try {
      return await application.get('QuietSidecarService').moveEntry(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.delete': async (input) => {
    try {
      return await application.get('QuietSidecarService').deleteEntry(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.duplicate': async (input) => {
    try {
      return await application.get('QuietSidecarService').duplicateEntry(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.import_asset': async (input) => {
    try {
      return await application.get('QuietSidecarService').importAsset(input)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.recover': async (input) => {
    try {
      return await application.get('QuietSidecarService').recoverLibrary(input.library)
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.status': async () => application.get('QuietSidecarService').getStatus()
}
