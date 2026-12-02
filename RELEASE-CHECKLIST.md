# 发版检查清单

这份清单来自 v0.2.0–v0.2.5 连续踩过的坑，每条都对应一次真实事故。发版前逐条打勾。

## 背景：三次翻车都发生在「我这边通过、用户那边失败」

| 版本 | 问题 | 根因 |
|---|---|---|
| v0.2.0 | 「已损坏，无法打开」 | 主程序 adhoc 签名声称含 resources 但未签入 |
| v0.2.2 | 启动即报 `Data directory unavailable` | 继承了官方 Cherry Studio 的 v1 配置 |
| v0.2.3 | 打开模块报 `live-library.qmdb 404` | 默认库路径写死成开发临时目录 |

共同点：**验证环境 = 开发环境**，从没模拟过干净机器。

---

## 一、源码层面

- [ ] 没有写死的开发路径。搜一遍：

```bash
grep -rn "/tmp/quiet-m1\|/Users/cherryai001\|/private/tmp/quiet" src/ --include="*.ts" --include="*.tsx"
```

- [ ] 默认路径都来自 `app.getPath(...)`，且在目录不存在时能自动创建
- [ ] 仓库源码与将要发布的二进制一致（AGPL 要求）：`rsync -a cherry/src/ publish/src/` 后提交

## 二、签名与打包

- [ ] `codesign --verify --deep --strict` 通过（**打包后必查**，不能只看文件存在）：

```bash
codesign --verify --deep --strict "dist/mac-arm64/Cherry Quiet.app" && echo OK
```

- [ ] 签名后再出 dmg（顺序：sign → dmg），出完再从 dmg 里挂载复核一次
- [ ] 随包二进制存在且可执行：`ls -l .../Resources/quiet-md-bin/quiet-sidecar`，权限含 `x`
- [ ] Bundle ID 与官方区分：`com.yinsenw.cherryquiet`

## 三、干净环境验证（最容易漏）

- [ ] **删掉数据目录后启动**，确认应用能自己创建：

```bash
rm -rf ~/Documents/"Cherry Quiet"
# 启动后应自动重建该目录，界面正常
```

- [ ] **模拟旧版配置存在**：确认不会去读官方 v1 的 `~/.cherrystudio/config/config.json`
- [ ] 用新的 profile 启动（`CS_DEV_PROFILE_ROOT=/tmp/clean-profile`），确认能走完引导

## 四、功能最小闭环

- [ ] 新建文档 → **磁盘出现文件**（不是只在界面）
- [ ] 关掉应用重开 → 文档还在
- [ ] 编辑已有文档 → 保存 → 磁盘 sha 变化
- [ ] 库目录设成不可写（`chmod 500`）→ 新建时有明确报错，界面不留幽灵文档
- [ ] 已知不支持的入口（SQLite / CSV）点击后**有可见提示**，不能静默

## 五、按钮遍历

编译期无法脚本化，用坐标法走一遍（方法见 `M1-NOTES.md` 第 6 节）：

- [ ] 「+」菜单 10 项逐个点，记录结果
- [ ] 侧栏 / 顶栏控件逐个点，收集 console 错误
- [ ] 零静默失败：每个按钮要么有反应，要么有明确提示

## 六、发布

- [ ] dmg 上传后从 Release 页确认资产大小正确
- [ ] Release 说明写清：**未签名**、需要 `xattr -dr com.apple.quarantine`、已知限制
- [ ] 装到干净路径试打开一次（`/Applications`，不是 dmg 里直接双击）

---

## 一条原则

**「我这边能跑」不是证据。** 每次发版前，至少做一次「把测试痕迹全删掉」的运行——
数据目录、配置、profile 全部从零开始。前三次翻车，全都是因为开发时的状态恰好掩盖了问题。
