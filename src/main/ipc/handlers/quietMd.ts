import { BrowserWindow, dialog } from 'electron'

import { application } from '@application'
import { t } from '@main/i18n'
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
  'quiet_md.import_paths': async (input) => {
    try {
      return await application.get('QuietSidecarService').importPaths(input)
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
  'quiet_md.pick_folders': async (input) => {
    const parentWindow = BrowserWindow.getFocusedWindow() ?? BrowserWindow.getAllWindows()[0]
    const options: Electron.OpenDialogOptions = {
      title: t('dialog.select_folder'),
      properties: ['openDirectory', 'multiSelections', 'createDirectory'],
      ...(input?.defaultPath ? { defaultPath: input.defaultPath } : {})
    }
    const { canceled, filePaths } = parentWindow
      ? await dialog.showOpenDialog(parentWindow, options)
      : await dialog.showOpenDialog(options)
    if (canceled || filePaths.length === 0) {
      return { canceled: true, paths: [] }
    }
    return { canceled: false, paths: filePaths }
  },
  'quiet_md.pick_import_paths': async (input) => {
    const parentWindow = BrowserWindow.getFocusedWindow() ?? BrowserWindow.getAllWindows()[0]
    let options: Electron.OpenDialogOptions
    switch (input.kind) {
      case 'markdown':
        options = {
          title: t('dialog.open_file'),
          properties: ['openFile', 'multiSelections'],
          filters: [
            { name: 'Markdown', extensions: ['md', 'markdown', 'mdown'] },
            { name: t('dialog.all_files'), extensions: ['*'] }
          ]
        }
        break
      case 'docxml':
        options = {
          title: t('dialog.open_file'),
          properties: ['openFile', 'multiSelections'],
          filters: [
            { name: 'DocxXML', extensions: ['xml'] },
            { name: t('dialog.all_files'), extensions: ['*'] }
          ]
        }
        break
      case 'folder':
        options = {
          title: t('dialog.select_folder'),
          properties: ['openDirectory']
        }
        break
      case 'siyuan':
        options = {
          title: t('dialog.open_file'),
          properties: ['openFile', 'openDirectory'],
          filters: [
            { name: 'SiYuan (.sy.zip)', extensions: ['zip'] },
            { name: t('dialog.all_files'), extensions: ['*'] }
          ]
        }
        break
    }
    if (input.defaultPath) {
      options.defaultPath = input.defaultPath
    }
    const { canceled, filePaths } = parentWindow
      ? await dialog.showOpenDialog(parentWindow, options)
      : await dialog.showOpenDialog(options)
    if (canceled || filePaths.length === 0) {
      return { canceled: true, paths: [] }
    }
    return { canceled: false, paths: filePaths }
  },
  'quiet_md.pick_asset_paths': async (input) => {
    const parentWindow = BrowserWindow.getFocusedWindow() ?? BrowserWindow.getAllWindows()[0]
    const options: Electron.OpenDialogOptions =
      input.kind === 'image'
        ? {
            title: t('dialog.open_file'),
            properties: ['openFile'],
            filters: [
              { name: 'Images', extensions: ['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'svg', 'avif', 'ico'] },
              { name: t('dialog.all_files'), extensions: ['*'] }
            ]
          }
        : {
            title: t('dialog.open_file'),
            properties: ['openFile', 'multiSelections'],
            filters: [{ name: t('dialog.all_files'), extensions: ['*'] }]
          }
    if (input.defaultPath) {
      options.defaultPath = input.defaultPath
    }
    const { canceled, filePaths } = parentWindow
      ? await dialog.showOpenDialog(parentWindow, options)
      : await dialog.showOpenDialog(options)
    if (canceled || filePaths.length === 0) {
      return { canceled: true, paths: [] }
    }
    return { canceled: false, paths: filePaths }
  },
  'quiet_md.set_library': async (input) => {
    try {
      const libraryPath = await application.get('QuietSidecarService').setLibraryPath(input.libraryPath)
      return { libraryPath }
    } catch (error) {
      toIpcError(error)
    }
  },
  'quiet_md.status': async () => application.get('QuietSidecarService').getStatus()
}
