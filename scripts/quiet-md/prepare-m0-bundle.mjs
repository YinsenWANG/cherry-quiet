import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const cherryRoot = process.cwd()
const quietRepo = path.resolve(process.env.QUIET_MD_REPO ?? path.join(cherryRoot, '../quiet'))
const prebuiltDist = process.env.QUIET_MD_PREBUILT_DIST ? path.resolve(process.env.QUIET_MD_PREBUILT_DIST) : null
const outDir = path.join(cherryRoot, 'resources/quiet-md-web')
const stageRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'quiet-m0-stage-'))
const wasmStage = path.join(stageRoot, 'web')
const mergedZhLib = path.join(stageRoot, 'library-zh-merged')

try {
  // 1. 复用已构建的 WASM 产物，或调用 quiet/web/build.sh 生成 quiet_md.js、quiet_md_bg.wasm 与 fonts/*
  if (prebuiltDist) {
    fs.cpSync(prebuiltDist, wasmStage, { recursive: true })
  } else {
    execFileSync('zsh', [path.join(quietRepo, 'web/build.sh'), wasmStage], {
      cwd: quietRepo,
      stdio: 'inherit',
      env: { ...process.env }
    })
  }

  // 2. 合并中文示例库与共享英文库 .assets 图片，运行 bundle.py 同时产出 zh.qmdb 和 libraries/zh/.assets/*
  fs.cpSync(path.join(quietRepo, 'shared-mock/library-zh'), mergedZhLib, { recursive: true })
  fs.cpSync(path.join(quietRepo, 'shared-mock/library/.assets'), path.join(mergedZhLib, '.assets'), {
    recursive: true
  })
  fs.mkdirSync(path.join(wasmStage, 'libraries'), { recursive: true })
  const qmdbOut = path.join(wasmStage, 'libraries/zh.qmdb')
  execFileSync('python3', [path.join(quietRepo, 'web/bundle.py'), mergedZhLib, qmdbOut], {
    cwd: quietRepo,
    stdio: 'inherit'
  })

  // 3. 外置 web/index.html 的内联样式与三段启动脚本，满足无 'unsafe-inline' 的严格 CSP
  fs.writeFileSync(
    path.join(wasmStage, 'quiet-boot.css'),
    [
      'html, body { margin: 0; height: 100%; overflow: hidden; background: #f4f5f4; }',
      'canvas { display: block; width: 100%; height: 100%; outline: none; }',
      '#status { position: fixed; inset: 0; display: grid; place-items: center; font: 500 14px/1.4 -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif; color: #6b716e; pointer-events: none; }',
      '#status:empty { display: none; }'
    ].join('\n') + '\n'
  )

  fs.writeFileSync(
    path.join(wasmStage, 'quiet-boot.js'),
    [
      'function preload(href) {',
      '  const l = document.createElement("link");',
      '  l.rel = "preload"; l.as = "fetch"; l.crossOrigin = "anonymous"; l.href = href;',
      '  document.head.append(l);',
      '}',
      'for (const f of ["Inter-Regular", "Inter-Medium", "Inter-SemiBold", "Inter-Bold", "JetBrainsMono-Regular"]) {',
      '  preload(`fonts/${f}.ttf`);',
      '}',
      '{',
      '  const lib = new URLSearchParams(location.search).get("lib");',
      '  const mode = new URLSearchParams(location.search).get("mode");',
      '  if (mode !== "hosted") preload(`libraries/${/^[\\w-]+$/.test(lib || "") ? lib : "zh"}.qmdb`);',
      '}',
      'window.quietErrors = [];',
      'const rawErr = console.error.bind(console);',
      'console.error = (...a) => { window.quietErrors.push(a.map(String).join(" ").slice(0, 600)); rawErr(...a); };',
      'import("./quiet_md.js")',
      '  .then((m) => m.default())',
      '  .catch((e) => {',
      '    const el = document.getElementById("status");',
      '    if (el) el.textContent = "Failed to start Quiet (" + e + ").";',
      '    console.error(e);',
      '  });'
    ].join('\n') + '\n'
  )

  const strictHtml =
    [
      '<!doctype html>',
      '<html lang="zh-CN">',
      '<head>',
      '<meta charset="utf-8">',
      '<meta name="viewport" content="width=device-width, initial-scale=1">',
      '<title>Quiet Notes</title>',
      '<link rel="stylesheet" href="./quiet-boot.css">',
      '<link rel="modulepreload" href="./quiet_md.js">',
      '<link rel="preload" as="fetch" crossorigin href="./quiet_md_bg.wasm" type="application/wasm">',
      '</head>',
      '<body>',
      '<div id="status">Loading…</div>',
      '<script type="module" src="./quiet-boot.js"></script>',
      '</body>',
      '</html>'
    ].join('\n') + '\n'
  fs.writeFileSync(path.join(wasmStage, 'index.html'), strictHtml)

  // 4. 自检关键离线产物完整性（WASM、字体、zh.qmdb、懒加载图片目录 libraries/zh/.assets、零内联脚本/样式）
  const lazyAssetsDir = path.join(wasmStage, 'libraries/zh/.assets')
  const requiredFiles = [
    'quiet_md.js',
    'quiet_md_bg.wasm',
    'quiet-boot.js',
    'quiet-boot.css',
    'fonts/Inter-Regular.ttf',
    'libraries/zh.qmdb'
  ]
  for (const rel of requiredFiles) {
    if (!fs.existsSync(path.join(wasmStage, rel))) throw new Error(`Missing required bundle file: ${rel}`)
  }
  if (!fs.existsSync(lazyAssetsDir) || fs.readdirSync(lazyAssetsDir).length === 0) {
    throw new Error('Missing lazy images in libraries/zh/.assets')
  }
  if (/<style\b/i.test(strictHtml) || /<script(?![^>]*\bsrc=)/i.test(strictHtml)) {
    throw new Error('Inline script/style detected in generated index.html')
  }

  // 5. 原子替换目标目录 resources/quiet-md-web
  fs.rmSync(outDir, { recursive: true, force: true })
  fs.cpSync(wasmStage, outDir, { recursive: true })
  console.log(`Prepared offline bundle at ${outDir}`)
} finally {
  fs.rmSync(stageRoot, { recursive: true, force: true })
}
