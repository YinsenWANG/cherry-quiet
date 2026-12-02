# M1 实现记录：决策、验证与遗留

这份文档记录 M1 阶段（真落盘）的关键决策和验证证据，供后续接手者参考。
M0 只做到「能看」，M1 才让编辑真正写进磁盘。

## 1. 架构

```
Cherry 渲染进程（React）
  └ QuietMdPage：iframe 承载 quiet.md 的 WASM 界面
       │ postMessage（校验 event.origin === 'cherry-quiet://app'）
  Cherry 主进程
    ├ QuietProtocolService：只读协议 cherry-quiet://app/ 提供静态资源
    └ QuietSidecarService：spawn sidecar，NDJSON over stdin/stdout
         │
  Rust sidecar（native/quiet-sidecar/）
    └ fdl_core::Store → 真实 .md / .xml / .board 文件
```

为什么 sidecar 而不是在 Cherry 里直接写：quiet.md 的存储层（原子写、历史快照、链接重写、
格式序列化）都在 `fdl_core` 里，用 Rust 复用这些既有实现，比在 Node 侧重写一遍安全得多。

## 2. 数据安全不变量

这几条是 M1 的核心，任何改动都不能破坏：

| 不变量 | 实现 | 验证方式 |
|---|---|---|
| 保存必须带基线 | 请求携带 `expected_sha256`，磁盘不符返回 `CONFLICT_MODIFIED`，不写盘 | 改磁盘后用旧 sha 保存 → 拒绝，磁盘 sha 前后一致 |
| 新建必须排他 | `expected_sha256` 为空时目标已存在 → `CONFLICT_EXISTS` | 重命名到已存在的名字 → 拒绝，磁盘快照不变 |
| 先记日志再动文件 | `.quiet/host-ops/<op_id>.json`，分阶段 `preparing → body_committed → committed` | 造 `body_committed` 场景，恢复时比对 sha 决定完成还是冲突 |
| 部分完成可恢复 | `asset_copied` / `files_moved` 等中间态补跑剩余步骤；补不齐则干净回滚 | 造半成品现场，重启后 `quiet check` 回到 0 issues |
| 幂等 | 回执索引 `.quiet/sidecar-op-receipts.json`，同 `op_id` 重放返回 `replayed:true` | 同 op_id 连发两次，文件只有一份 |
| 并发不丢更新 | 按文档互斥锁 + 库级读写锁；同文档同基线只允许一个成功 | 同一进程并发两条保存，一个 ok 一个 CONFLICT_MODIFIED |
| 不改的就别改 | 无改动保存时 sha256 完全一致；未知字段原样保留 | DocxXML / 画板往返 sha256 对比，塞入未知标签后仍在 |
| 表格操作拒绝 | 涉及 SQLite 的改名/移动返回 `UNSUPPORTED_TABLE_OP`，并指出被哪个表哪个单元格引用 | 用真实 sqlite 表引用笔记后执行改名 |

## 3. 验证记录（每条都是真机实测）

| 阶段 | 内容 | 关键证据 |
|---|---|---|
| 3b | 编辑器接入 | 磁盘 sha 由 `0297792b…` 变 `d812a37c…`；冲突时红色提示且磁盘保留外部修改；杀掉 sidecar 后不显示「已保存」 |
| 4a | 目录树 + 链接重写 | 改名后 `Hub.xml` 出链、`Sibling.md` 相对链接、`[[wiki]]` 全部指向新路径，`quiet check` 0 issues |
| 4b | 附件导入 | `.assets/<sha16>-name.ext`；重复导入只存一份；`../../etc/passwd` 被 `INVALID_PATH` 拒绝；101MB 文件 `ASSET_TOO_LARGE` |
| 4c | 格式保真 | DocxXML 无改动保存 sha256 完全一致；手塞 `<x-future-field>` 保存后仍在 |
| 4d | 递归复制 | 副本内部链接指向副本（不是原件）；2/6 项完成的崩溃现场恢复后补齐 6 项；源缺失时干净回滚 |
| 4e | 并发 | 同文档同基线并发：一个 ok、一个 CONFLICT_MODIFIED；10 篇并发保存 327–455ms（非全局锁退化） |
| 4f | 历史快照 | 保存 v2 时快照内容为 v1（被覆盖的版本）；<300s 不重复快照；恢复 v1 后改 v3 链路完整 |

**4f 顺带修掉一个隐蔽 bug**：4e 引入的并发快路径绕过了 `fdl_core::Store::save`，
导致常规保存完全不生成历史快照——日常编辑正常，但历史悄悄失效。已改为复用
`fdl_core::versions::snapshot`。

## 4. 遗留问题与下一步（M1-B）

接真实用户目录前必须过的三道门禁（来自方案评审）：

1. **旧草稿不能覆盖外部新稿**：sidecar 重启后用新基线重试旧草稿的场景，需要 CAS 之外的重放协议
2. **首次显示「已保存」即可独立读回**：不能等到下次打开才验证
3. **SQLite 原件、历史与伴随文件保护**：表格相关操作的完整保护

其他未覆盖：多窗口双开同一库、撤销历史、大文件分片。

## 5. 复现方式

```bash
# sidecar 单独测试（不需要 Cherry）
cd native/quiet-sidecar && cargo build
printf '%s\n' '{"op":"create","library":"/tmp/lib","id":"d1","kind":"md","title":"测试","body":"# hi"}' \
  | ./target/debug/quiet-sidecar

# Cherry 端
source env.sh   # Node 24.22.3 + cargo
pnpm install && pnpm dev
```

## 6. 按钮遍历记录（v0.2.5 实测）

quiet.md 的界面是 GPUI 画在 canvas 上的，DOM 里查不到按钮，所以用坐标点击 + 控制台错误
捕获 + 截图来遍历。以下是「+」菜单 10 项在打包版上的结果。

| 菜单项 | 结果 | 说明 |
|---|---|---|
| 文档（DocxXML） | ✅ | 新建即落盘为 `.xml` |
| Markdown | ✅ | 新建即落盘为 `.md` |
| 画板 | ✅ | 落盘为 `.excalidraw` |
| 文件夹 | ✅ | 目录真实创建 |
| 数据库（SQLite） | ⛔ 明确拒绝 | WASM 构建不支持，弹红色提示而非静默 |
| 导入 Markdown 文件 | ✅ | 弹原生文件对话框（md 过滤）→ sidecar 导入 |
| 导入文件夹 | ✅ | 弹目录对话框 → 递归导入 |
| 从其他应用导入 | ✅ | Obsidian / SiYuan / Typora |
| 导入 DocxXML | ✅ | 文件对话框 + `validate_docxml` 校验 |
| 从 CSV 新建数据库 | ⛔ 明确拒绝 | 提示使用桌面版 |

侧栏与顶栏控件：文件夹图标、布局切换、库下拉、`+`、网格、搜索、更多、设置 — 均可点开且无控制台错误。

### 遍历方法（可复用）

1. 用 CDP 连上 `--remote-debugging-port`，attach 到主窗口 target
2. `Input.dispatchMouseEvent` 点击绝对坐标（坐标 = 截图坐标 × 显示缩放）
3. 每次点击后收集 `Runtime.consoleAPICalled`(error/warning) 与 `Runtime.exceptionThrown`
4. 截图存档，人工确认界面变化
5. 每步后按 Esc 关闭弹层，避免状态污染

### 一个教训

v0.2.5 之前「新建不落盘」和「导入无反应」都是**零错误输出**的静默失败：
console 干净、界面无提示。只跑主流程（编辑已有文档保存）发现不了，必须逐按钮点。
