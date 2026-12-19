# 路线图

每个阶段以**退出条件**结束：全部满足才进入下一阶段。阶段内的功能各自开 worktree 开发，并经独立 QA 验收。

## Phase 0 — 曳光弹（技术风险前置）

目标：用最少代码打穿“窗口 → 外形 → 弹簧 → 输入”整条链路，暴露最难的 Windows 问题。

- Cargo workspace 与四个 crate 骨架；固定 `third_party/luajit` 子模块，配置 `.cargo/config.toml`（`LUA_INC`/`LUA_LIB`/`LUA_LIB_NAME=lua51`/`LUA_LINK=dylib`）与延迟加载/输出拷贝，使 `cargo test --workspace` 开箱通过（尚不接入插件运行时）。
- 置顶、不激活、逐像素透明的 DirectComposition 窗口，位于主显示器顶部居中。
- D3D11 SDF 胶囊；点击后用弹簧在 compact ↔ expanded 两个尺寸间变形，可中途打断。
- 命中测试 spike：对比双窗口分离与单窗口 `SetWindowRgn` 的阴影裁剪、点击穿透和 DWM 同步开销，见 [ADR-0006](adr/0006-split-render-and-input-windows.md)。
- 帧统计覆盖层（帧时间、是否丢帧）。

退出条件：

- [ ] 144 Hz 显示器上变形全程无丢帧（PresentMon 证据），连续快速点击时动画从当前速度续接。
- [ ] Island 外形以外的区域点击穿透到下方窗口；外形内可点击；不抢焦点。
- [ ] 空闲 10 分钟 CPU < 0.1%、0 帧。
- [ ] 100% / 150% / 200% DPI 下尺寸正确，拖到另一显示器后正确重建。

## Phase 1 — 核心体验

- `island-core`：View 树、栈布局、`TextMeasurer`、Key 差分、内容过渡（numeric / blur / fade）、迁移身份匹配。
- 显示模型（[ADR-0008](adr/0008-display-model-channels-attached-expansion.md)）：Activity / Alert 模型、Channel 用户策略、两层 Arbiter（锚点层 / 展开层、peek / banner / prominent 抢占与排队）；compact / 同舱 minimal / expanded（S/M/L/XL）全部 Presentation；锚点 + 定点附着展开体与液态迁移。
- 无缝多单元融合与全桌面液桥（[ADR-0010](adr/0010-seamless-multi-segment-fusion.md)）：单条连续纯黑胶囊无缝承载 `1..N` 个单元（宽裕上限 `work_w - 288`、纯黑留白零分割线、悬停同心浅底、超限同舱精简与悬停舒展）；左键撕出单 Activity、右键/`Alt`+左键整条平移 Detached Blob、桌面任意两个胶囊间靠近拉桥与无缝合体；按分组持久化有序 Placement（持久化线程）；覆盖显示器的渲染窗口、逻辑坐标覆盖工作区的输入窗口与按簇交换链，实测回填 ADR-0010（现行输入窗矩形随交互区域收紧）。
- DirectWrite 文本、图像、系统图标字形、进度与环。
- 用 Rust 硬编码的假 Activity 与假 Alert（含各打扰等级与 Channel 策略组合）驱动全部状态（尚无插件）。

退出条件：视觉规格中的每一条状态转场（含 2.6 拖动脱离与融合、2.7 附着展开与迁移、2.8 Alert 等级；全屏相关条目以模拟 Hidden 上下文验证）都可复现，且与规格数值一致（设计 + QA 共同验收）；core 测试覆盖弹簧、布局、两层仲裁与抢占、迁移身份匹配、液桥状态与 Placement 钳制；16 个 Detached Blob 同时运动时 UI 线程 p99 < 2 ms，全部静止后 0 帧。

## Phase 2 — 插件运行时

- 按[安装记录](adr/0014-managed-plugin-installations.md)加载插件，解析 Header / Settings / Channels；每插件 VM + 带 Win32 消息泵线程；Lua 表 → View 转换；有界合并通道；`config.toml` 的 Channel 策略覆盖与热重载。
- 内核提供 `island.activity`、`island.alert`（`on_end` 结局回传）、`island.transient`、事件回传（最新 View 按钮回调、`presentation` 变化）、定时器、`island.wait`、日志。
- 无闪烁热重载（1 s Activity 宽限期）、Safe Mode、CPU 看门狗与卡死线程放弃策略、无分配模块地址崩溃归因。
- 整目录 `*.dll` 影子拷贝（同时覆盖 `require` C 模块与 `island.native`）、`island.h`（ABI 2，含 `busy_begin/end`）；用本仓库测试夹具验证 FFI 与 Lua C 模块。
- 提供 `sdk/lib/lua51.lib`；开发时[为 LuaLS 引入 `sdk/lua`](plugin-api/runtime.md)。

退出条件：插件夹具可独立运行；故意写死循环 / 抛错 / 原生崩溃的三个夹具插件分别被看门狗、错误恢复、Safe Mode 正确处理（无头集成测试覆盖）；Debug 或 `dev-tools` 构建显式指定 `--dev-plugins DIR` 后，保存开发源码 ≤ 300 ms 生效。

## Phase 3 — 插件自带原生模块

- [插件包独立交付](adr/0015-self-contained-plugins.md)：插件携带所需原生模块和依赖，`package.cpath` 只查该插件本代影子目录。
- 宿主提供通用 SDK 和可选的 [island.presentation](design/plugin-presentation.md)。

退出条件：宿主独立构建与测试；两个插件各自加载、热重载同名 DLL 互不影响；内核 crate 的依赖树中不出现 `Windows.Media.*`、`Windows.Devices.*`、`Windows.System.Power`。

## Phase 4 — 打磨

- 托盘菜单、开机自启、单实例（二次启动前置 `NodeLane Island 插件与偏好`）、事件驱动全屏隐藏、降低动态效果（三态策略：默认跟随系统 / 始终降低动态 / 始终完整动效，复用快响应临界阻尼弹簧）。
- 延后交互与可访问性：多显示器策略（跟随光标 / 跟随前台窗口 / 主屏 / 指定显示器）、自绘右键紧凑菜单、全局快捷键（默认 `Win+Alt+I`，支持可选改绑与冲突检测）与键盘焦点环导航。
- [NodeLane Island 插件与偏好](design/preferences.md)：按需打开 [GPUI 窗口](adr/0013-gpui-preferences-window.md)，五页共用 WinUI 3 风格组件。支持停靠与渠道管理、真实预览和手动试发；商店详情保留列表上下文，已安装插件可离线配置、诊断和解除 Safe Mode 隔离。凭据、差分写回与撤销遵循[两层契约](adr/0011-plugin-preferences-two-tier-contract.md)。

退出条件：[qa-checklist.md](qa-checklist.md) 全部通过；通过 `NodeLane Island 插件与偏好` 与直接编辑 `config.toml` 均能热生效且保持一致；关窗后 Island 空闲仍满足 0 帧与内存预算。

## Phase 5 — 分发

- 首发 [Windows x64 ZIP](distribution.md)：带版本及签名的宿主、动态 LuaJIT、VC++ 运行库、第三方许可和完整性清单。默认不带插件，可通过 `-Plugins` 附带本地签名包。整包升级或回退，用户数据单独保留。
- [插件商店](design/updates-and-store.md#插件安装与更新)与[发布 CLI](design/plugin-publishing.md#打包与发布)：启动时默认同签自动更新，支持逐项或批量更新。与双击本地包导入共用安装流程，原子替换安装记录后立即热重载。

退出条件：在干净 Windows 11 和 Windows 10 22H2 环境中通过签名与完整性校验、加载全部随包组件、升级与回退演练，并完成[桌面验收](qa-checklist.md)。

## 暂不做

安装器、sparse package、内置编辑器/编译器、跨平台、Island 内文本输入、插件自定义着色器。
