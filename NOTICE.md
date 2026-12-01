# 来源与许可说明

## 上游

本项目是 **Cherry Studio** 的分支（fork）：

- 上游：https://github.com/CherryHQ/cherry-studio
- 基线提交：`7e75f57c`（v2.2.5）
- 许可证：**AGPL-3.0**（见 `LICENSE`）

根据 AGPL-3.0，本分支同样以 AGPL-3.0 发布，修改部分与上游一并提供源码。

## 集成组件：quiet.md

- 上游：https://github.com/s1dashu/quiet-md
- 许可证：**MIT**
- 本项目通过其 WebAssembly 构建，在 Cherry Studio 的启动台里作为「Quiet 笔记」入口运行

### 关于 quiet.md 的图标（重要）

quiet.md 的 `assets/icons/` 与部分 `assets/editor-icons/` 来自 **Nucleo**，其商业授权
**明确排除在 MIT 之外**（详见 quiet.md 的 `THIRD_PARTY.md`）。

**因此本仓库不包含 quiet.md 的 WASM 构建产物**，也不分发这些图标。
使用者需要自行从 quiet.md 源码构建，并在自己承担相应授权核实的前提下使用。

## 本仓库的改动

相对上游 Cherry Studio，本分支增加了：

- 启动台第一栏的「Quiet 笔记」入口（`quiet_md`）
- 只读特权协议 `cherry-quiet://app/`，从随包资源目录加载 quiet.md 的 WASM 界面
- 对应的路由页、图标、i18n 键与打包配置

详见 `README-QUIET.md`。
