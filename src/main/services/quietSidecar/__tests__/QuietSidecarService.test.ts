import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import { afterEach, describe, expect, it } from 'vitest'

import { readPersistedQuietLibraryDir, resolveQuietLibraryDir, writePersistedQuietLibraryDir } from '../libraryPath'
import { QuietSidecarClient, QuietSidecarError } from '../QuietSidecarService'

const REAL_SIDECAR_BIN = path.resolve(process.cwd(), 'resources/quiet-md-bin/quiet-sidecar')

function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}

describe('QuietSidecarClient', () => {
  const tempDirs: string[] = []
  const clients: QuietSidecarClient[] = []

  const makeTempDir = (prefix: string): string => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
    tempDirs.push(dir)
    return dir
  }

  afterEach(async () => {
    while (clients.length > 0) {
      const client = clients.pop()!
      await client.stop()
    }
    while (tempDirs.length > 0) {
      fs.rmSync(tempDirs.pop()!, { recursive: true, force: true })
    }
  })

  it('spawns real quiet-sidecar, verifies handshake, writes/reads/updates docs, handles NOT_FOUND, and stops cleanly', async () => {
    expect(fs.existsSync(REAL_SIDECAR_BIN)).toBe(true)
    const library = makeTempDir('quiet-sidecar-lib-')

    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)

    await client.start()
    const status = client.getStatus()
    expect(status.alive).toBe(true)
    expect(status.pid).toBeGreaterThan(0)
    expect(status.handshakeVerified).toBe(true)
    expect(status.supportedOps).toEqual(
      expect.arrayContaining(['create', 'create_folder', 'save', 'read', 'rename', 'move', 'delete', 'recover'])
    )

    const created = await client.saveDoc({
      library,
      id: 'doc-1',
      title: 'Unit Test Note',
      body: '# Unit Test Note\n\nVersion 1',
      opId: 'op-unit-create-1'
    })
    expect(created.id).toBe('doc-1')
    expect(created.path.endsWith('.md')).toBe(true)
    expect(fs.existsSync(created.path)).toBe(true)

    const readV1 = await client.readDoc({ library, id: 'doc-1' })
    expect(readV1.sha256).toBe(created.sha256)
    expect(readV1.body).toContain('Version 1')

    const updated = await client.saveDoc({
      library,
      id: 'doc-1',
      title: 'Unit Test Note',
      body: '# Unit Test Note\n\nVersion 2',
      expectedSha256: created.sha256,
      opId: 'op-unit-save-2'
    })
    expect(updated.sha256).not.toBe(created.sha256)

    const readV2 = await client.readDoc({ library, id: 'doc-1' })
    expect(readV2.body).toContain('Version 2')

    await expect(client.readDoc({ library, id: 'missing-doc-id' })).rejects.toMatchObject({
      name: 'QuietSidecarError',
      code: 'NOT_FOUND'
    })

    const pid = status.pid!
    await client.stop()
    expect(client.getStatus().alive).toBe(false)
    expect(isProcessAlive(pid)).toBe(false)
  })

  it('rejects with SIDECAR_TIMEOUT on slow requests and keeps later responses aligned when a late reply arrives', async () => {
    const dir = makeTempDir('quiet-sidecar-stub-')
    const stubScript = path.join(dir, 'stub.mjs')
    fs.writeFileSync(
      stubScript,
      `
import readline from 'node:readline';
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.op === 'handshake') {
    process.stdout.write(JSON.stringify({ ok: false, code: 'INVALID_REQUEST', error: 'unknown op "handshake"; expected "create", "save", "read"' }) + '\\n');
    return;
  }
  if (req.op === 'slow') {
    setTimeout(() => {
      process.stdout.write(JSON.stringify({ ok: true, id: 'slow-id', path: '/tmp/slow.md', sha256: 'aaa' }) + '\\n');
    }, 180);
    return;
  }
  if (req.op === 'read') {
    // Queue behind the slow reply by waiting slightly longer so the late reply arrives first.
    setTimeout(() => {
      process.stdout.write(JSON.stringify({ ok: true, id: req.id, path: '/tmp/fast.md', sha256: 'bbb', title: 'Fast', kind: 'md', body: 'fast-body' }) + '\\n');
    }, 240);
  }
});
      `.trim()
    )

    const client = new QuietSidecarClient({
      binaryPath: process.execPath,
      args: [stubScript],
      requestTimeoutMs: 80
    })
    clients.push(client)

    await client.start()

    await expect(client.sendRaw({ op: 'slow', library: '/tmp', id: 'slow-id' }, 60)).rejects.toMatchObject({
      code: 'SIDECAR_TIMEOUT'
    })

    // The next request must receive its own 'fast-body' reply, not the stale late 'slow-id' reply.
    const fast = await client.sendRaw({ op: 'read', library: '/tmp', id: 'fast-id' }, 1_000)
    expect(fast.ok).toBe(true)
    if (fast.ok) {
      expect(fast.id).toBe('fast-id')
      expect(fast.body).toBe('fast-body')
    }
  })

  it('escalates to SIGTERM when a child ignores stdin EOF during stop()', async () => {
    const dir = makeTempDir('quiet-sidecar-stub-hang-')
    const stubScript = path.join(dir, 'ignore-eof.mjs')
    fs.writeFileSync(
      stubScript,
      `
import readline from 'node:readline';
const keepAlive = setInterval(() => {}, 10_000);
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.op === 'handshake') {
    process.stdout.write(JSON.stringify({ ok: false, code: 'INVALID_REQUEST', error: 'unknown op "handshake"; expected "create"' }) + '\\n');
  }
});
process.on('SIGTERM', () => {
  clearInterval(keepAlive);
  process.exit(0);
});
      `.trim()
    )

    const client = new QuietSidecarClient({
      binaryPath: process.execPath,
      args: [stubScript],
      gracefulShutdownMs: 120
    })
    clients.push(client)

    await client.start()
    const pid = client.getStatus().pid!
    expect(pid).toBeGreaterThan(0)

    await client.stop()
    expect(client.getStatus().alive).toBe(false)
    expect(isProcessAlive(pid)).toBe(false)
  })

  it('executes tree ops (create_folder, create in folder, rename/move with link rewrite, CONFLICT_EXISTS, delete to trash) against real quiet-sidecar', async () => {
    const library = makeTempDir('quiet-sidecar-tree-')
    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()

    const folderA = await client.createFolder({ library, id: 'fld-a', title: 'FolderA', opId: 'op-fa' })
    const folderB = await client.createFolder({ library, id: 'fld-b', title: 'FolderB', opId: 'op-fb' })
    expect(fs.statSync(folderA.path).isDirectory()).toBe(true)

    const target = await client.saveDoc({
      library,
      id: 'doc-t',
      parent: 'fld-a',
      title: 'NoteA',
      body: 'Target body\n',
      opId: 'op-t'
    })
    expect(path.dirname(target.path)).toBe(folderA.path)

    const ref = await client.saveDoc({
      library,
      id: 'doc-r',
      title: 'Ref',
      body: 'Link [NoteA](FolderA/NoteA.md) and [[FolderA/NoteA]].\n',
      opId: 'op-r'
    })

    const renamed = await client.renameEntry({
      library,
      id: 'doc-t',
      title: 'NoteRenamed',
      expectedSha256: target.sha256,
      opId: 'op-ren'
    })
    expect(renamed.path).toBe(path.join(folderA.path, 'NoteRenamed.md'))
    expect(fs.readFileSync(ref.path, 'utf8')).toContain('FolderA/NoteRenamed.md')
    expect(fs.readFileSync(ref.path, 'utf8')).toContain('[[FolderA/NoteRenamed]]')

    const moved = await client.moveEntry({
      library,
      id: 'doc-t',
      parent: 'fld-b',
      expectedSha256: renamed.sha256,
      opId: 'op-mv'
    })
    expect(moved.path).toBe(path.join(folderB.path, 'NoteRenamed.md'))
    expect(fs.readFileSync(ref.path, 'utf8')).toContain('FolderB/NoteRenamed.md')

    // Conflict on duplicate folder name must fail with CONFLICT_EXISTS
    await expect(client.createFolder({ library, title: 'FolderB', opId: 'op-dup-fb' })).rejects.toMatchObject({
      code: 'CONFLICT_EXISTS'
    })

    // Soft-delete moves file into .quiet/trash/
    const deleted = await client.deleteEntry({
      library,
      id: 'doc-t',
      expectedSha256: moved.sha256,
      opId: 'op-del'
    })
    expect(deleted.trashed).toBe(true)
    expect(fs.existsSync(moved.path)).toBe(false)
    expect(fs.existsSync(deleted.path)).toBe(true)
    expect(deleted.path.includes(path.join('.quiet', 'trash'))).toBe(true)
  })

  it('imports assets atomically with content dedup, rejects path traversal and >100MB files', async () => {
    const library = makeTempDir('quiet-sidecar-asset-lib-')
    const srcDir = makeTempDir('quiet-sidecar-asset-src-')
    const pngPath = path.join(srcDir, 'sample.png')
    const pngBytes = Buffer.from(
      '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
      'hex'
    )
    fs.writeFileSync(pngPath, pngBytes)

    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()
    expect(client.getStatus().supportedOps).toContain('import_asset')

    const doc = await client.saveDoc({
      library,
      id: 'doc-asset',
      title: 'AssetDoc',
      body: '# AssetDoc\n',
      opId: 'op-doc-asset'
    })

    const imp1 = await client.importAsset({
      library,
      id: 'doc-asset',
      sourcePath: pngPath,
      expectedSha256: doc.sha256,
      opId: 'op-imp-1'
    })
    expect(imp1.deduplicated).toBe(false)
    expect(imp1.assetRel).toMatch(/^\.assets\/[0-9a-f]{16}-sample\.png$/)
    expect(fs.existsSync(imp1.assetPath)).toBe(true)
    expect(fs.readFileSync(doc.path, 'utf8')).toContain(`![sample.png](${imp1.assetRel})`)

    // Duplicate import with different opId -> deduplicated, exact same assetPath, single file on disk
    const imp2 = await client.importAsset({
      library,
      id: 'doc-asset',
      sourcePath: pngPath,
      opId: 'op-imp-2'
    })
    expect(imp2.deduplicated).toBe(true)
    expect(imp2.assetPath).toBe(imp1.assetPath)
    expect(fs.readdirSync(path.join(library, '.assets')).filter((n) => !n.startsWith('.'))).toHaveLength(1)

    // Path traversal filename rejected with INVALID_PATH
    await expect(
      client.importAsset({
        library,
        id: 'doc-asset',
        sourcePath: pngPath,
        filename: '../../etc/passwd',
        opId: 'op-escape'
      })
    ).rejects.toMatchObject({ code: 'INVALID_PATH' })

    // >100 MiB sparse file rejected with ASSET_TOO_LARGE
    const hugePath = path.join(srcDir, 'huge.bin')
    const fd = fs.openSync(hugePath, 'w')
    fs.ftruncateSync(fd, 100 * 1024 * 1024 + 1)
    fs.closeSync(fd)

    await expect(
      client.importAsset({
        library,
        id: 'doc-asset',
        sourcePath: hugePath,
        opId: 'op-huge'
      })
    ).rejects.toMatchObject({ code: 'ASSET_TOO_LARGE' })
  })

  it('round-trips DocxXML and Excalidraw boards losslessly, preserves unknown fields, and rejects unsupported constructs', async () => {
    const library = makeTempDir('quiet-sidecar-fidelity-')
    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()

    const xmlPayload = [
      '<title icon="📘" x-future-title="v2">Spec</title>',
      '<h1>Overview</h1>',
      '<p x-future-p="keep">Paragraph <b>bold</b></p>',
      '<x-future-block version="9">{"a":1}</x-future-block>',
      ''
    ].join('\n')

    const createdDoc = await client.saveDoc({
      library,
      id: 'xml-1',
      title: 'Spec',
      kind: 'doc',
      body: xmlPayload,
      opId: 'op-xml-create'
    })
    const readDoc = await client.readDoc({ library, id: 'xml-1' })
    expect(readDoc.kind).toBe('doc')
    expect(readDoc.body).toBe(xmlPayload)

    // Unchanged save preserves exact sha256 and unknown attributes/tags
    const savedDoc = await client.saveDoc({
      library,
      id: 'xml-1',
      title: readDoc.title,
      body: readDoc.body,
      expectedSha256: readDoc.sha256,
      opId: 'op-xml-rt'
    })
    expect(savedDoc.sha256).toBe(createdDoc.sha256)
    expect(fs.readFileSync(createdDoc.path, 'utf8')).toBe(xmlPayload)

    // Board with unknown root/appState fields round-trips byte-for-byte
    const boardPayload = `${JSON.stringify(
      {
        type: 'excalidraw',
        version: 2,
        source: 'https://quiet.md',
        elements: [],
        appState: {
          gridSize: 20,
          gridStep: 5,
          gridModeEnabled: false,
          viewBackgroundColor: '#ffffff',
          'x-future-app': { theme: 'sepia' }
        },
        files: {},
        'x-future-field': { a: 1 }
      },
      null,
      2
    )}\n`

    const createdBoard = await client.saveDoc({
      library,
      id: 'board-1',
      title: 'Diagram',
      kind: 'board',
      body: boardPayload,
      opId: 'op-board-create'
    })
    const readBoard = await client.readDoc({ library, id: 'board-1' })
    expect(readBoard.kind).toBe('board')
    expect(readBoard.body).toBe(boardPayload)

    const savedBoard = await client.saveDoc({
      library,
      id: 'board-1',
      body: readBoard.body,
      expectedSha256: readBoard.sha256,
      opId: 'op-board-rt'
    })
    expect(savedBoard.sha256).toBe(createdBoard.sha256)
    expect(fs.readFileSync(createdBoard.path, 'utf8')).toBe(boardPayload)

    // Unsupported constructs fail without modifying disk
    await expect(
      client.saveDoc({
        library,
        id: 'xml-1',
        body: '<!DOCTYPE doc [<!ENTITY a "b">]><title>Spec</title><p>&a;</p>\n',
        expectedSha256: savedDoc.sha256,
        opId: 'op-xml-doctype'
      })
    ).rejects.toMatchObject({ code: 'UNSUPPORTED_CONSTRUCT' })
    expect(fs.readFileSync(createdDoc.path, 'utf8')).toBe(xmlPayload)

    await expect(
      client.saveDoc({
        library,
        id: 'board-1',
        body: JSON.stringify({
          type: 'excalidraw',
          version: 2,
          elements: [{ id: 'u1', type: 'future-3d-mesh', x: 0, y: 0 }],
          appState: {},
          files: {}
        }),
        expectedSha256: savedBoard.sha256,
        opId: 'op-board-unsupported'
      })
    ).rejects.toMatchObject({ code: 'UNSUPPORTED_CONSTRUCT' })
    expect(fs.readFileSync(createdBoard.path, 'utf8')).toBe(boardPayload)

    await expect(
      client.saveDoc({
        library,
        id: 'xml-1',
        body: '<title>Spec</title><p>unclosed',
        expectedSha256: savedDoc.sha256,
        opId: 'op-xml-bad'
      })
    ).rejects.toMatchObject({ code: 'INVALID_FORMAT' })
    expect(fs.readFileSync(createdDoc.path, 'utf8')).toBe(xmlPayload)
  })

  it('duplicates folders recursively, rewrites internal links, guards tables/conflicts, and recovers partial copy', async () => {
    const library = makeTempDir('quiet-sidecar-dup-')
    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()
    expect(client.getStatus().supportedOps).toContain('duplicate')

    await client.createFolder({ library, id: 'fld-a', title: 'A', opId: 'op-mk-a' })
    await client.createFolder({ library, id: 'fld-sub', title: 'sub', parent: 'fld-a', opId: 'op-mk-sub' })
    await client.saveDoc({
      library,
      id: 'd2',
      title: 'doc2',
      parent: 'fld-a',
      body: '# Doc 2\n\nTarget doc.\n',
      opId: 'op-d2'
    })
    await client.saveDoc({
      library,
      id: 'd1',
      title: 'doc1',
      parent: 'fld-a',
      body: '# Doc 1\n\nLinks to [[A/doc2]] and [rel](../A/doc2.md).\n',
      opId: 'op-d1'
    })
    await client.saveDoc({
      library,
      id: 'd3',
      title: 'doc3',
      parent: 'fld-sub',
      body: '# Doc 3\n\nNested note.\n',
      opId: 'op-d3'
    })
    fs.writeFileSync(path.join(library, 'A/sub/attach.png'), Buffer.from('fake-png-bytes'))

    const dup = await client.duplicateEntry({
      library,
      id: 'fld-a',
      title: 'A copy',
      opId: 'op-dup-a'
    })
    expect(dup.kind).toBe('folder')
    expect(dup.copiedCount).toBe(6)
    expect(dup.resultRootId).toBe(dup.id)
    expect(fs.readFileSync(path.join(library, 'A copy/doc1.md'), 'utf8')).toContain('[[A copy/doc2]]')
    expect(fs.readFileSync(path.join(library, 'A copy/sub/attach.png'))).toEqual(Buffer.from('fake-png-bytes'))

    // Existing target -> CONFLICT_EXISTS
    await expect(
      client.duplicateEntry({ library, id: 'fld-a', title: 'A copy', opId: 'op-dup-conflict' })
    ).rejects.toMatchObject({ code: 'CONFLICT_EXISTS' })

    // Partial journal crash recovery -> rolls forward remaining items and rewrites links
    fs.mkdirSync(path.join(library, 'A partial'), { recursive: true })
    const origD1 = fs.readFileSync(path.join(library, 'A/doc1.md'), 'utf8')
    fs.writeFileSync(path.join(library, 'A partial/doc1.md'), origD1)
    const now = new Date().toISOString()
    fs.mkdirSync(path.join(library, '.quiet/host-ops'), { recursive: true })
    fs.writeFileSync(
      path.join(library, '.quiet/host-ops/op-crash-dup.json'),
      JSON.stringify({
        op_id: 'op-crash-dup',
        doc_id: 'fld-a',
        kind: 'folder',
        expected_sha256: null,
        payload_sha256: '',
        planned_path: path.join(library, 'A partial'),
        state: 'copying',
        started_at: now,
        updated_at: now,
        op: 'duplicate',
        title: 'A partial',
        source_path: path.join(library, 'A'),
        source_rel: 'A',
        planned_rel: 'A partial',
        actual_path: path.join(library, 'A partial'),
        result_root_id: '',
        source_items: [
          { rel: 'A', id: 'fld-a', kind: 'folder', dest_rel: 'A partial' },
          { rel: 'A/doc1.md', id: 'd1', kind: 'md', dest_rel: 'A partial/doc1.md' },
          { rel: 'A/doc2.md', id: 'd2', kind: 'md', dest_rel: 'A partial/doc2.md' },
          { rel: 'A/sub', id: 'fld-sub', kind: 'folder', dest_rel: 'A partial/sub' },
          { rel: 'A/sub/doc3.md', id: 'd3', kind: 'md', dest_rel: 'A partial/sub/doc3.md' },
          { rel: 'A/sub/attach.png', id: '', kind: 'file', dest_rel: 'A partial/sub/attach.png' }
        ],
        completed_items: [
          {
            source_rel: 'A',
            source_id: 'fld-a',
            dest_rel: 'A partial',
            dest_id: '',
            kind: 'folder',
            completed_at: now
          },
          {
            source_rel: 'A/doc1.md',
            source_id: 'd1',
            dest_rel: 'A partial/doc1.md',
            dest_id: '',
            kind: 'md',
            completed_at: now
          }
        ]
      })
    )

    const rec = await client.recoverLibrary(library)
    expect(rec.ok).toBe(true)
    expect(rec.recovered).toBe(1)
    expect(rec.items[0]?.action).toBe('completed_duplicate')
    expect(fs.existsSync(path.join(library, 'A partial/sub/doc3.md'))).toBe(true)
    expect(fs.existsSync(path.join(library, 'A partial/sub/attach.png'))).toBe(true)
    expect(fs.readFileSync(path.join(library, 'A partial/doc1.md'), 'utf8')).toContain('[[A partial/doc2]]')

    // Folder with .sqlite table -> UNSUPPORTED_TABLE_OP and zero writes
    fs.writeFileSync(path.join(library, 'A/sub/Data.sqlite'), Buffer.from('SQLite format 3\0'))
    await expect(
      client.duplicateEntry({ library, id: 'fld-a', title: 'A with table', opId: 'op-dup-tbl' })
    ).rejects.toMatchObject({ code: 'UNSUPPORTED_TABLE_OP' })
    expect(fs.existsSync(path.join(library, 'A with table'))).toBe(false)
  })

  it('handles concurrent saves on 10 docs, same-doc CAS conflicts, and save+rename without deadlock', async () => {
    const library = makeTempDir('quiet-sidecar-conc-')
    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()

    // 1) Create 10 documents, then save all 10 concurrently over one sidecar stdio pipe.
    const baselines: Array<{ id: string; title: string; sha256: string; path: string }> = []
    for (let i = 0; i < 10; i++) {
      const id = `conc-doc-${i}`
      const title = `ConcDoc${i}`
      const created = await client.saveDoc({
        library,
        id,
        title,
        body: `# ${title}\n\nInitial ${i}\n`,
        opId: `op-conc-init-${i}`
      })
      baselines.push({ id, title, sha256: created.sha256, path: created.path })
    }

    const parResults = await Promise.all(
      baselines.map((doc, i) =>
        client.saveDoc({
          library,
          id: doc.id,
          title: doc.title,
          body: `# ${doc.title}\n\nParallel body ${i}\n`,
          expectedSha256: doc.sha256,
          opId: `op-conc-save-${i}`
        })
      )
    )
    expect(parResults).toHaveLength(10)
    for (let i = 0; i < 10; i++) {
      expect(parResults[i].id).toBe(baselines[i].id)
      expect(fs.readFileSync(baselines[i].path, 'utf8')).toContain(`Parallel body ${i}`)
    }

    // 2) Same-doc concurrent CAS saves with identical baseline sha: exactly one wins, one gets CONFLICT_MODIFIED.
    const targetDoc = baselines[0]
    const currentSha = parResults[0].sha256
    const [r1, r2] = await Promise.allSettled([
      client.saveDoc({
        library,
        id: targetDoc.id,
        title: targetDoc.title,
        body: `# ${targetDoc.title}\n\nWinner payload ONE\n`,
        expectedSha256: currentSha,
        opId: 'op-same-race-1'
      }),
      client.saveDoc({
        library,
        id: targetDoc.id,
        title: targetDoc.title,
        body: `# ${targetDoc.title}\n\nWinner payload TWO\n`,
        expectedSha256: currentSha,
        opId: 'op-same-race-2'
      })
    ])
    const fulfilled = [r1, r2].filter((r) => r.status === 'fulfilled')
    const rejected = [r1, r2].filter((r) => r.status === 'rejected')
    expect(fulfilled).toHaveLength(1)
    expect(rejected).toHaveLength(1)
    expect(rejected[0].reason).toMatchObject({ code: 'CONFLICT_MODIFIED' })
    const diskAfterRace = fs.readFileSync(targetDoc.path, 'utf8')
    const winnerSha = fulfilled[0].value.sha256
    const readBack = await client.readDoc({ library, id: targetDoc.id })
    expect(readBack.sha256).toBe(winnerSha)
    expect(readBack.body).toBe(diskAfterRace)

    // 3) Concurrent save(doc A) + rename(doc B) in the same library without deadlock.
    const [saveRes, renameRes] = await Promise.all([
      client.saveDoc({
        library,
        id: baselines[1].id,
        title: baselines[1].title,
        body: `# ${baselines[1].title}\n\nSaved alongside rename\n`,
        expectedSha256: parResults[1].sha256,
        opId: 'op-alongside-save'
      }),
      client.renameEntry({
        library,
        id: baselines[2].id,
        title: 'ConcDoc2Renamed',
        expectedSha256: parResults[2].sha256,
        opId: 'op-alongside-rename'
      })
    ])
    expect(saveRes.id).toBe(baselines[1].id)
    expect(renameRes.path).toContain('ConcDoc2Renamed.md')
    expect(fs.readFileSync(baselines[1].path, 'utf8')).toContain('Saved alongside rename')
    expect(fs.existsSync(path.join(library, 'ConcDoc2Renamed.md'))).toBe(true)
  })

  it('creates native .quiet/history snapshots of previous Markdown content and throttles short intervals', async () => {
    expect(fs.existsSync(REAL_SIDECAR_BIN)).toBe(true)
    const library = makeTempDir('quiet-sidecar-history-')

    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    await client.start()

    const created = await client.saveDoc({
      library,
      id: 'doc-hist-e2e',
      title: 'SnapshotNote',
      body: '# SnapshotNote\n\nBody v1\n',
      opId: 'op-hist-e2e-1'
    })
    const diskV1 = fs.readFileSync(created.path, 'utf8')
    const idMap = JSON.parse(fs.readFileSync(path.join(library, '.quiet', 'sidecar-ids.json'), 'utf8'))
    const quietId: string = idMap.docs['doc-hist-e2e'].quiet_id
    const historyDir = path.join(library, '.quiet', 'history', quietId)
    expect(fs.existsSync(historyDir)).toBe(false)

    // Save v2 -> creates snapshot #1 containing previous on-disk text (v1), not v2.
    const savedV2 = await client.saveDoc({
      library,
      id: 'doc-hist-e2e',
      title: 'SnapshotNote',
      body: '# SnapshotNote\n\nBody v2\n',
      expectedSha256: created.sha256,
      opId: 'op-hist-e2e-2'
    })
    const snapsAfterV2 = fs.readdirSync(historyDir).filter((f) => f.endsWith('.md'))
    expect(snapsAfterV2).toHaveLength(1)
    expect(fs.readFileSync(path.join(historyDir, snapsAfterV2[0]), 'utf8')).toBe(diskV1)
    expect(fs.readFileSync(created.path, 'utf8')).toContain('Body v2')

    // Immediate save v2b (< 300s) -> throttled, still 1 snapshot.
    const savedV2b = await client.saveDoc({
      library,
      id: 'doc-hist-e2e',
      title: 'SnapshotNote',
      body: '# SnapshotNote\n\nBody v2b\n',
      expectedSha256: savedV2.sha256,
      opId: 'op-hist-e2e-3'
    })
    expect(fs.readdirSync(historyDir).filter((f) => f.endsWith('.md'))).toHaveLength(1)

    // Identical content save -> no new snapshot.
    await client.saveDoc({
      library,
      id: 'doc-hist-e2e',
      title: 'SnapshotNote',
      body: '# SnapshotNote\n\nBody v2b\n',
      expectedSha256: savedV2b.sha256,
      opId: 'op-hist-e2e-4'
    })
    expect(fs.readdirSync(historyDir).filter((f) => f.endsWith('.md'))).toHaveLength(1)
  })

  it('fails fast with SIDECAR_NOT_RUNNING when binary path does not exist', async () => {
    const client = new QuietSidecarClient({ binaryPath: '/nonexistent/quiet-sidecar-bin' })
    await expect(client.start()).rejects.toBeInstanceOf(QuietSidecarError)
    expect(client.getStatus().alive).toBe(false)
  })

  it('persists and resolves library path with CLI > env > persisted > default precedence', () => {
    const base = makeTempDir('quiet-lib-state-')
    const docsDir = path.join(base, 'Documents')
    const libA = path.join(base, 'lib-a')
    const libB = path.join(base, 'lib-b')
    const stateFile = path.join(base, 'state', 'quiet-state.json')
    fs.mkdirSync(libA, { recursive: true })
    fs.mkdirSync(libB, { recursive: true })

    expect(readPersistedQuietLibraryDir(stateFile)).toBeUndefined()

    writePersistedQuietLibraryDir(stateFile, libB)
    expect(readPersistedQuietLibraryDir(stateFile)).toBe(path.resolve(libB))

    // Precedence: persisted wins over default when CLI/env are absent
    expect(resolveQuietLibraryDir([], {}, readPersistedQuietLibraryDir(stateFile), docsDir)).toBe(path.resolve(libB))
    // Env wins over persisted
    expect(
      resolveQuietLibraryDir([], { CHERRY_QUIET_LIBRARY: libA }, readPersistedQuietLibraryDir(stateFile), docsDir)
    ).toBe(path.resolve(libA))
    // CLI flag wins over env and persisted
    expect(
      resolveQuietLibraryDir(
        [`--quiet-library=${libB}`],
        { CHERRY_QUIET_LIBRARY: libA },
        readPersistedQuietLibraryDir(stateFile),
        docsDir
      )
    ).toBe(path.resolve(libB))

    // Deleted persisted directory falls back safely to default
    fs.rmSync(libB, { recursive: true, force: true })
    expect(readPersistedQuietLibraryDir(stateFile)).toBeUndefined()
    expect(resolveQuietLibraryDir([], {}, readPersistedQuietLibraryDir(stateFile), docsDir)).toBe(
      path.join(docsDir, 'Cherry Quiet')
    )
  })

  it('invokes onUnexpectedExit when SIGKILL hits sidecar and succeeds after restart + recoverLibrary', async () => {
    const library = makeTempDir('quiet-sidecar-respawn-')
    let unexpectedDetail: { pid: number | null; code: number | null; signal: NodeJS.Signals | null } | null = null
    let resolveExit!: () => void
    const exitSeen = new Promise<void>((resolve) => {
      resolveExit = resolve
    })

    const client = new QuietSidecarClient({
      binaryPath: REAL_SIDECAR_BIN,
      onUnexpectedExit: (detail) => {
        unexpectedDetail = detail
        resolveExit()
      }
    })
    clients.push(client)
    await client.start()

    const firstPid = client.getStatus().pid
    expect(firstPid).not.toBeNull()

    const created = await client.saveDoc({
      library,
      id: 'doc-respawn',
      title: 'RespawnDoc',
      body: '# RespawnDoc\n\nV1\n',
      opId: 'op-respawn-1'
    })

    // Kill the child hard with SIGKILL
    process.kill(firstPid as number, 'SIGKILL')
    await exitSeen
    expect(unexpectedDetail).toMatchObject({ pid: firstPid, signal: 'SIGKILL' })
    expect(client.isAlive()).toBe(false)

    // Restart, run recoverLibrary, and verify subsequent save succeeds on the new PID
    await client.start()
    const newPid = client.getStatus().pid
    expect(newPid).not.toBeNull()
    expect(newPid).not.toBe(firstPid)

    const recovered = await client.recoverLibrary(library)
    expect(recovered.ok).toBe(true)

    const saved = await client.saveDoc({
      library,
      id: 'doc-respawn',
      title: 'RespawnDoc',
      body: '# RespawnDoc\n\nV2 after crash\n',
      expectedSha256: created.sha256,
      opId: 'op-respawn-2'
    })
    expect(saved.sha256).not.toBe(created.sha256)
    expect(fs.readFileSync(saved.path, 'utf8')).toContain('V2 after crash')
  })

  it('rejects unreadable library in initLibrary with PERMISSION_DENIED', async () => {
    const unreadable = makeTempDir('quiet-sidecar-unreadable-')
    fs.chmodSync(unreadable, 0o000)
    const client = new QuietSidecarClient({ binaryPath: REAL_SIDECAR_BIN })
    clients.push(client)
    try {
      await client.start()
      await expect(client.initLibrary(unreadable, 5_000)).rejects.toMatchObject({
        code: 'PERMISSION_DENIED'
      })
    } finally {
      fs.chmodSync(unreadable, 0o755)
    }
  })
})
