# Cherry Studio + quiet.md（M0）

在 Cherry Studio 的启动台里内置 **quiet.md** 作为一个功能入口。

## 当前状态：M0 演示

**这是一个演示版本，编辑内容不会保存。** quiet.md 的官方 WASM 构建是纯内存态，
关闭或刷新页面后编辑内容丢失。真正的落盘需要额外的原生 sidecar，属于后续阶段。

## 仓库里已附带 WASM 产物（附授权提示）

`resources/quiet-md-web/` 已包含构建好的 quiet.md WASM 产物，开箱可用。

**授权提示**：产物中包含 quiet.md 的部分 Nucleo 商业图标，这些图标**不在 MIT 范围内**。
下游分发前请自行确认授权覆盖情况，或删除该目录后自行构建。

如需自行构建（例如想替换图标）：

```bash
git clone --depth 1 https://github.com/s1dashu/quiet-md /tmp/quiet-md
cd /tmp/quiet-md
rustup target add wasm32-unknown-unknown
# wasm-bindgen 版本需与 Cargo.lock 中锁定的一致
cargo install wasm-bindgen-cli --version <见 Cargo.lock> --locked
FAST=1 ./web/build.sh <输出目录>
```

然后把产物复制到本仓库的 `resources/quiet-md-web/`：

```
resources/quiet-md-web/
├── quiet_md.js
├── quiet_md_bg.wasm
├── index.html
└── fonts/
```

再按 Cherry Studio 的正常流程安装依赖并启动：

```bash
corepack prepare pnpm@<见 package.json 的 packageManager> --activate
pnpm install --frozen-lockfile
pnpm dev
```

## 入口

启动台 → 第一栏「应用」 → **Quiet 笔记**

## 与上游的差异

见 `NOTICE.md`。核心改动集中在：

- `src/renderer/utils/sidebar.ts`：注册 `quiet_md` 应用
- `src/renderer/pages/quietMd/`：承载页面（iframe）
- `src/main/services/quietProtocol/`：`cherry-quiet://` 只读协议
- `electron-builder.yml`：`resources/quiet-md-web` 的打包映射

## 许可

AGPL-3.0，与上游 Cherry Studio 一致。
