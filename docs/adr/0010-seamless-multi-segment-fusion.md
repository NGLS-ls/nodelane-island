# 无缝多单元融合与全桌面液桥

## 核心决策

1. **无缝融合（单胶囊多单元）**：
   - 任意数量的 **Activity** 融合后，在静止态均呈现为**同一条连续纯黑胶囊 Blob**（短轴 `34 DIP`，`R = 17 DIP`），内部沿主轴排列的**单元（Segment）**承载各个 Activity。上下边及自由停放横排，左右边竖排。每条 Blob 独立选择方向，换边时轮廓变形，元素迁移，不旋转文字或图标。
   - 单元之间平时保持纯黑留白，**不绘制任何分割线**；仅当指针悬停在某单元上时，浮现与胶囊外框严格同心的单元浅底胶囊（`surface.hover`，按下为 `surface.pressed`）。
2. **可定位的 Dock 与同舱三级自适应密度**：
   - **Dock** 支持八个工作区预设，默认上中。右键或 `Alt` + 左键整条移动含 Idle 的 Dock，松手保存最近的工作区边和沿边比例，或底部任务栏的左右侧别，不参与合体，不改变目标显示器策略。任务栏只用实测空隙；空间不足时保留侧别并退回同侧工作区，见[视觉规格](../design/visual-and-motion.md)。
   - Dock 和 Detached Blob 共用同一套密度判断。[精简触发长度](../design/preferences.md#布局与导航)默认取胶囊可用主轴长度，用户可按所在屏工作区宽度或高度指定更早的触发点。超出时按 Priority 从低到高逐个收窄为 Minimal，横排悬停时原地舒展，竖排悬停时向内附着横向 Compact。只有仍超出实际可用长度才折叠队尾，以三点提示，由滚轮轮换。
   - 侧边 Activity 依次使用 `compact.vertical`、`minimal`、插件图标。专用竖排仍回调 `compact`，两种回退均回调 `minimal`，不引入第四种 Presentation。
   - Dock 的[更多](../design/visual-and-motion.md#31-dock-按需唤出与更多)将隐藏的 Activity 竖排，每行复用一条真实 Compact 胶囊，以液桥连接上一行。这样可保留完整读数、点击与拖出手势。各行临时并入 Dock 簇，按可用高度与簇容量限制可见行数。浏览不改变单元顺序或 Placement。
3. **全桌面任意位置对等融合与撕裂**：
   - **Dock** 与 **Detached Blob** 均可无缝容纳 `1..N` 个单元。每屏底部任务栏每侧只容纳一条胶囊，Dock 优先，其余按停放顺序使用空隙。无法进入时保留侧别，在同侧工作区避让；仅指针落在任务栏内目标胶囊的吸附框时才合体。
   - **撕出单个 Activity**：在 Dock 或含 `≥ 2` 个单元的 Detached Blob 上，**左键按住某单元拖动**（位移 `≥ 4 DIP`）将该 Activity 单独液态撕出（`k = 24 DIP`，`g = 12 DIP` 断桥），原胶囊平滑收缩闭合。
   - **整条平移 Detached Blob**：在单单元 Detached Blob 上左键拖动，或在任意 Detached Blob 上**右键拖动 / `Alt` + 左键拖动**（位移 `≥ 4 DIP`），整条平移该 Detached Blob（静止右键单击 `< 4 DIP` 保留给 Phase 4 右键菜单）。
   - **松手顺序**：优先无缝合体，其次吸附边缘，最后自由停放。靠近 Dock 或另一静止 Detached Blob 至 `g ≤ 6.5 DIP` 时拉出 `smooth-min` 液桥；在相连态或落入目标 `16 DIP` 吸附框时，按目标主轴（横排 X、竖排 Y）插入。边缘吸附进入 `24 DIP`、离开 `40 DIP`，角落换边回差 `8 DIP`。
4. **定点附着展开与插件零感知契约**：
   - 单击多单元胶囊中的单元，**展开体**对准该单元主轴中心向工作区内侧液态附着生成，液态迁移仅发生在该单元与展开体之间，胶囊内其余单元留在原位照常实时更新；单击同胶囊内另一单元时，展开体重定向至该单元。
   - `peek` Alert 在横排作为临时首单元滑入，竖排在内侧附着，`1.5 s` 后收回，不遮蔽其他常驻单元。
   - **插件零感知**：插件声明各呈现的 View 与 Channel；单元排布、压缩与 Placement 由宿主负责。

## 渲染、输入与持久化

- **渲染窗口与按簇交换链**：Dock 换屏时保留其他屏的 Detached Blob，沿用[一对窗口](0006-split-render-and-input-windows.md)和一次指针捕获。渲染窗口覆盖所有 `rcMonitor` 的外接矩形。输入窗的逻辑坐标覆盖所有 `rcWork` 的外接矩形并向下延伸至虚拟桌面底部，实际窗口矩形则紧跟当帧可交互像素行的外接矩形，不保留覆盖工作区的透明大窗。各屏在 Stage 中占用不相交的 DIP 区间，跨屏拖动直接切换区间，不跨屏插值或连接液桥。各簇按所在屏 DPI 转换，渲染裁到该屏，输入裁到其工作区。任务栏内仅胶囊本体接受与各自实测空隙相交的轮廓输入。每个**簇**对应一个 DirectComposition visual 与一条按 `64` 物理像素分桶的三缓冲预乘 BGRA 交换链：
  - 静止态下，无论一条胶囊内无缝融合了多少个单元，在几何上都只是 **1 个胶囊 SDF Blob**（内部单元在同一张 D2D 离屏纹理上排版），因此多插件无缝融合**不消耗额外 SDF 槽位**。
  - 展开体与其锚点同簇；与目标 Blob（Dock 或任意 Detached Blob）保持液桥连接的拖动/飞行 Blob 临时并入目标簇（每簇最多 8 个 SDF Blob）。静止的簇不提交，空闲仍为零帧。
  - 簇内绘制以浮点原点计算相对位置，DirectWrite 直接按当前变换绘制字形。整簇平移只提交整物理像素的 visual 偏移，避免合成器再次采样文字；取整误差不写入局部坐标，纯平移仍复用原光栅。
  - 展开、收起和切换单元时，按当前轮廓和目标轮廓的并集预留画布，形变期间固定原点。交换链的 `Present` 和 visual 的 `Commit` 可能在不同帧生效。必须换原点时，用 DirectComposition 表面将新链首帧与偏移一起提交，下次重绘才切回交换链。静止时无需额外提交。
  - 每条绘制管线只在创建线程使用单线程 D3D11 设备，偏好预览另建设备。模糊临时纹理按需创建，簇静止即释放。运动期间最多保留 4 条闲置交换链，停止且松手后只留 1 条不超过 262144 像素的小链用于再次拖出；无活跃簇时清空。回收随最后一帧完成，不另设定时器。
- **着色器**：耦合对在深重叠（`g ≤ -24 DIP`）使用零宽并集边 `min(d1, d2)`，跨过 `-24 DIP` 平滑过渡到二次 `smooth-min`，描边与透明度沿同一插值权重连续混合；无连接边的重叠 Blob 按 Z 序分层绘制。
- **输入**：输入窗 `HRGN` 为全部活跃 Blob 区域的并集，窗口矩形同步收紧为该区域的像素外接矩形；拖动期间持有 `SetCapture`（兼容左键与右键拖动），失去捕获时 Detached Blob 按当前位置松手，Dock 还原原位置。
- **持久化**：`%LOCALAPPDATA%\Island\state\placement.toml` 按 Detached Blob 记录显示器标识 `monitor`、工作区归一化中心 `(fx, fy)`、可选吸附边 `edge` 与其内部**有序 `ActivityId` 列表**。任务栏额外记 `taskbar = true`，底边两角兼作侧别和回退位置。旧记录无边时按自由停放恢复。标识取显示器接口路径摘要，无路径时使用设备名摘要。无标识或未找到原屏时按主屏恢复，不改写记录。后台持久化线程原子保存分组。启动时若文件内容无效，线程将文件原子替换为空表。

## Considered Options

- **两侧分离**：静止时只能显示两个 Activity，且桌面其他位置无法融合。
- **胶囊内常驻分割线**：破坏纯黑液态实体的整体感；纯黑留白配悬停同心浅底更克制。
- **多单元 Detached Blob 默认左键整条移动、`Alt` 撕出单个**：导致“从 Dock 拖出单个”与“从 Detached Blob 拖出单个”手势分裂；左键恒为拖单元、右键或 `Alt`+左键整条平移更一致。
- **紧缩固定上限（如 `420 DIP`）**：在宽屏 PC 上过早把第 3–4 个插件压成图标；按工作区宽度留出窗口控制按钮安全区后放宽上限，能直接并排展示大量完整插件。

## Consequences

- `Arbiter` 与 `Stage` 将常驻部分建模为 `Dock`（有序可见单元列表）和若干 `DetachedGroup`（各自拥有坐标与有序 `ActivityId` 列表）。
- Alert 仍只附着在 Dock，Transient 由宿主就近定位。两者均不可拖动。全局同一时刻最多一个展开体（[ADR-0008](0008-display-model-channels-attached-expansion.md)）。
- 用户展开和临时岛共用岛外输入监听，结束后卸载。单独显示 Alert 无需监听，见[窗口与输入](../ARCHITECTURE.md#窗口与输入)。

## Phase 1 多单元融合与 16 个 Detached Blob 并发运动实测（2026-12-11）

Windows 11 Pro x64 Build 28000.2704，Ryzen 7 5800X（8 核 16 线程），AMD Radeon RX 6900 XT（驱动 32.0.21030.2001），Cargo 1.95.0，release 构建。主显示器为 5120×1440、96 DPI、120 Hz。该次测量的旧实现中，渲染窗口覆盖 5120×1440，输入窗口覆盖 5120×1392 工作区；现行输入窗矩形已按交互区域收紧。

`--cluster-spike` 恢复 16 个带文本与 Ring 的 Detached Blob，交替改变工作区上边界 12 次，使用 ETW `CSwitch` 扣除线程切出时间测量 UI 线程 CPU 耗时。840 个样本均取自 16 个 Detached Blob 同时移动的帧。

| 测量项 | 样本 | p50（µs） | p99（µs） |
|---|---:|---:|---:|
| 16 个 Detached Blob 同时运动，UI 线程 CPU | 840 | 573.3 | 1204.7 |
| 同一批帧，墙钟耗时 | 840 | 640.9 | 1454.8 |
| 消息分发与 Stage | 840 | 16.4 | 119.0 |
| 渲染与合成提交 | 840 | 54.1 | 441.1 |
| 输入区域更新 | 840 | 564.4 | 1050.3 |
| 创建三缓冲交换链、visual 并绑定内容 | 17 | 402.2 | 2924.1 |
| 跨 64 物理像素分桶的 `ResizeBuffers` | 132 | 412.6 | 627.3 |
| 一帧的全部 visual 偏移调用与一次 `Commit` | 1419 | 40.9 | 73.9 |

运动期间共推进 888 帧，提交 156 次 `Present`。16 条纯平移的 Detached Blob 交换链 `Present` 增量为 0。静止后连续 1010 ms，帧数与 `Present` 增量均为 0。采样期间 DirectComposition 报告 `occluded=true`，DXGI 未返回物理显示帧统计。

2026-12-12 可见桌面复测（`occluded=false`）。`--cluster-spike` 缺少 `CSwitch` 权限，不能扣除线程切出时间，两组墙钟上界均未通过 `< 2 ms` 门槛。纯平移的 Detached Blob 提交增量、静止后的帧数与提交增量均为 0。

| 显示器 | 同时运动帧数 | 墙钟 p99 | 输入区域 p99 | 静止观测 |
|---|---:|---:|---:|---:|
| 5120×1440，100%，120 Hz | 840 | 2.0801 ms | 1.7579 ms | 1013 ms |
| 2560×1440，150%，60 Hz | 408 | 2.6449 ms | 2.0015 ms | 1009 ms |

另跑 `--self-test --dump-frames`，以上两组分别检查 100、51 个迁移样本，均无相邻单元重叠。[DXGI 帧统计](0006-split-render-and-input-windows.md#165-hz-呈现与内存)累计 `miss / skip` 分别为 `154 / 158`、`1 / 1`，尚未达到全程无丢帧。

十分钟空闲验证实测 600012 ms，前后均为第 2958 帧，`Present` 增量为 0，单核折算进程 CPU 为 0.0000%。

开启系统输入法时，155 轮撕出与合体中的最后 50 轮提交 7950 次 `Present`，复用同一交换链池。进程句柄由 1071 降至 1069，GDI 对象数保持 5，USER 对象数从 18 增至 19。Win32k `UserHandleOperation` 在这两个采样点之间仅记录到测试进程后台线程新建一个输入法上下文（`HIMC`，类型 17）。该上下文在测试结束时销毁。三个采样点的 HWND 数均为 4。本地显存由 13828096 降至 10420224 字节，非本地显存保持 3747840 字节。

独立的鼠标手势资源测试在创建首个窗口前为该测试进程关闭输入法，沿用相同的 155 轮操作和资源断言。最后 50 轮提交 7950 次 `Present`，两条三缓冲交换链及其 visual 始终复用。Win32k 跟踪显示第 55 至 155 轮之间的 3 个窗口和 2 个输入法上下文身份稳定，退出时全部释放。进程句柄由 1063 降至 1061，GDI 与 USER 对象数均保持 5，本地显存由 13828096 降至 10158080 字节，非本地显存保持 3747840 字节。[ImmDisableIME 调用约定](https://learn.microsoft.com/windows/win32/api/imm/nf-imm-immdisableime)

复测使用以下命令。

```powershell
cargo run --release -p island --features dev-tools -- --cluster-spike
cargo run --release -p island --features dev-tools -- --dump-frames target/phase1-frames
cargo run --release -p island --features dev-tools -- --stats --dump-frames target/phase1-stats
cargo run --release -p island --features dev-tools -- --self-test --idle-seconds 600
cargo test --release -p island-win fifty_detach_fuse_cycles_reuse_gpu_pool_and_windows_handles -- --ignored --nocapture --test-threads=1
```
