# quiet.md 的改动

`quiet-md-hosted-mode.patch` 是对 https://github.com/s1dashu/quiet-md （基线 `980dafa`）的补丁。

## 为什么需要它

原版 quiet.md 的 WASM 构建只支持「从静态 `.qmdb` 包加载内存库」——刷新即丢，无法写回磁盘。
托管模式（在 Cherry Quiet 里运行）需要：

1. 从宿主提供的 `cherry-quiet://app/live-library.qmdb` 动态拉取真实磁盘库
2. 保存走宿主桥（`postMessage` → 主进程 → sidecar），而不是写内存
3. `SaveStatus` 只在收到宿主回执后才置为 `Saved`

## 应用方式

```bash
git clone --depth 1 https://github.com/s1dashu/quiet-md /tmp/quiet-md
cd /tmp/quiet-md && git apply /path/to/quiet-md-hosted-mode.patch
./web/build.sh <输出目录>    # 产物放到 resources/quiet-md-web/
```

quiet.md 本身是 MIT；其图标为 Nucleo 商业授权、排除在 MIT 之外，详见仓库根目录 NOTICE.md。
