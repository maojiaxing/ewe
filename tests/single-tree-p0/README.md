# 单树 Phase 0 · NSH 0.11.0

[设计与退出条件](../../docs/designs/single_tree_extensions_design.md#phase-0先验证不可替代的前提)。独立 Cargo 工作区，只在本目录运行；不导入工作台配置或启动真实业务。下面的命令从本目录执行。Rust 1.97+，Web 还需要 wasm32-unknown-unknown、支持 WASM 的 clang/llvm-ar、Node 和 Playwright。

## 复现

- `cargo run -- engine`：Linux 也能运行。使用临时目录、ewe LocalSigner 和真实 QuickJS，每次启动新建一个 Engine 和一条 HostChannel。自动等待两次磁盘 Trial 确认，约 20 秒。v3 会打印预期的 `P0 activation v3` 堆栈；成功以退出码 0 为准。
- `node web.cjs`：默认使用 Playwright 的 Chromium，可用 `CHROMIUM=/usr/bin/chromium` 覆盖。自动编译 WASM、App 和扩展，从 Cargo 元数据定位同版浏览器资源，从 ewe Web 宿主源码读取两条 CSP。临时 HTTP 服务仅监听回环地址。截图见 `target/{light,dark}.png`。
- `cargo run -- desktop`：仅 Windows、macOS，使用 `AppSource::Bundle`。保留本目录的 `target/desktop/` 以验证跨进程重启；重新开始一轮前，关闭样例并移走这个测试目录。

## 实测记录（Linux aarch64，Rust 1.100.1，NSH 0.11.0）

| 项目 | 结果 |
| --- | --- |
| QuickJS，无头引擎 | 通过。签包 v1 冷启动 → v2 热装 → v3 激活失败 → v2 第 3 代挂载 → 重建引擎选中磁盘 v2 → 卸载 → 再建引擎清单为空。扫描与运行时共用 `<support>/dev.ewe.desktop/updates/`。无头使用 ApproxTextEngine，不能证明窗口行为。 |
| Web，Chromium 150.0.7871.100 | 通过。单个 allow-scripts 业务帧、origin 为 null、单份 WASM，实际加载 rewrite.js。App 与两个扩展共享 SDK、nsh 和 nsh/base，打包后的 nsh:rt 正常渲染。父页模拟审批按钮可点击。v3 异常堆栈含 p0/v3.js，恢复 v2 后另一实例代次不变；整页重载由父页重新提供 v2。未接入真实审批服务。 |
| 共享组件 | 两个运行时均验证首帧 token、亮暗切换、非法颜色保留旧主题、全局计数继续更新、旧订阅和计时器停止。Web 另验证点击、可见文字和实际背景色，亮暗截图已核对。 |
| Web 100 轮 | 通过。穿插 10 次构建失败（不发布）、10 次激活失败、10 次卸载重挂，每轮只收到一次新事件。一次 CDP 采样中沙箱 GC 后 JS 堆 7,838,296 → 8,533,032 字节。含探针保留的旧代计数，未测 WASM/进程峰值或模块缓存上限，不能据此判定无泄漏。 |

**时序结论**：Web 的 dispose 返回时仍可能读到旧实例。验收先等节点移除，再发事件并核对清理记录。激活结果、实际挂载和磁盘确认需要分开记录。

## 尚未验收

1. Windows 和 macOS 各执行一次 desktop。首启显示 probe v1，确认 updates/extensions/mod.local.probe/current.nshpkg 已生成，再点 v2。待 trying 文件消失、current 更新后点 v3，检查终端恢复代次和界面 v2。退出重开仍应是 v2；点 remove 后退出重开，boot 清单应为空。核对开发与正式目录隔离。
2. 两平台对照旧工作台检查标题、菜单角色、亮暗外观、40 px 空白区拖窗、按钮点击、缩放边缘、系统控件与最大化；Windows 11 检查 Snap Layouts，macOS 检查红绿灯、全屏、最后窗口关闭和 Dock 重开。样例配置 lastWindowClosed；旧版 on_reopen 的等价行为及是否需 Rust 承接仍待确认。
3. 补旧工作台长会话、流式更新及大 Diff 的可交互时间、输入与顶栏点击 P95、峰值内存基线。最小样例没有真实草稿，草稿持久化和跨平台压力回归待测。P0 保持开放。
