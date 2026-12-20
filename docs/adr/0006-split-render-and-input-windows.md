# 分离渲染窗口与输入窗口

Phase 0 采用方案 A。渲染窗口使用 `WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED | WS_EX_TRANSPARENT`，与输入窗口分离。两个窗口均为置顶、不激活的工具窗口，响应 `MA_NOACTIVATE`。窗口范围与各屏裁切见 [ADR-0010](0010-seamless-multi-segment-fusion.md)。

矩形输入窗会截获端帽外角的点击。方案 A 用 `ExtCreateRegion` 和 `SetWindowRgn` 安装 SDF 内部的像素行，按物理像素中心取样。core 用同一 `L_n` 场的 `d ≤ 0` 判定悬停、按下和松开。输入窗的窗口矩形本身只包住当帧所有可交互像素行的外接矩形，并随展开、拖动、收起和任务栏空隙变化收紧；逻辑坐标仍以工作区为基准。部分截图工具按窗口矩形而非 `HRGN` 识别窗口，若输入窗保留整个工作区大小，即使像素全部点击穿透也会被当成整屏窗口。

[正文编辑框](../plugin-api/views/content.md#正文编辑框)只在用户激活后借用输入窗焦点。设置 `autofocus` 时，点击或键盘展开授权一次，正文可交互后兑现，悬停和插件刷新不授权。`WS_EX_NOREDIRECTIONBITMAP` 下普通 GDI 子窗口没有可见表面，故使用 `WS_CHILD | WS_EX_LAYERED` 的单行或多行 `EDIT`，按正文实时位置和 DPI 布局，受输入窗区域裁剪。宿主与桌面测试进程均声明 Windows 10 兼容性，以启用分层子窗口。输入法上下文仅从两个顶层窗解除，子窗口保留系统输入法、选区和撤销栈。

指针所在显示器可能与 Dock 不同。为让 [Transient](0008-display-model-channels-attached-expansion.md#transient) 原地展开，宿主按需在同一 UI 线程上创建另一对非激活窗口，按触发屏的工作区和 DPI 独立布局。这样 Dock 与 Detached Blob 保持原位，两个显示器仍共用输入仲裁与合成帧时钟。

现行区域更新和输入捕获规则见[窗口与输入](../ARCHITECTURE.md#窗口与输入)。下表为 Phase 0 方案对照，运动时使用内接矩形的探针数据不代表当前实现。

## Windows 11 实测

Build 26200，主屏 2560 × 1600，150% DPI，165 Hz，Release。独立进程创建纯白底板。探针从合成后的桌面取样，用 USER32 查询目标，并向中心、端帽外角、下缘阴影各注入一次有标记的点击。底板通过消息回报实际收到的松键；测量前后比较前台 HWND。

| 指标 | A · 独立输入窗 | B · 渲染窗按 Blob 包围盒设置区域 |
|---|---:|---:|
| 中心点击 | 输入窗 | 渲染窗 |
| 端帽外角点击 | 底板进程 | 渲染窗 |
| 下缘阴影处点击 | 底板进程 | 底板进程 |
| 中心 / 下缘外 3 DIP 桌面灰度（纯白为 255） | 0 / 217 | 0 / 255 |
| 确认松键目标，点击后前台 HWND 保持 | 3/3，是 | 3/3，是 |
| 60 个形变采样中调用 SetWindowRgn 的次数 | 2 | 60 |
| 每次区域检查或更新 p50 / p95，µs | 0.5 / 426.9 | 664.5 / 1372.0 |
| Present 后 DwmFlush p50 / p95，ms | 5.88 / 22.20 | 5.32 / 20.11 |

每个候选方案测量 60 个形变采样，包括展开与中途收起。A 在展开开始时清除区域，在中途收起时安装 Compact 区域。其余 58 次检查只在必要时调整矩形包围盒，百分位包含这些检查。旧版 A 每帧处理区域，p50 / p95 为 835.9 / 1684.2 µs。DwmFlush 仅用作探针的桌面合成围栏。B 裁掉了出血区，矩形角落也拦截了点击。A 保留可见阴影，两处外形外的点击均到达底板。

从当前工作区复测时运行 `cargo run --release -p island --features dev-tools -- --hit-test-spike`。需要可交互的输入桌面，约两秒的探针期间保持鼠标静止。普通启动使用 `cargo run --release -p island -- --stats`。

## 165 Hz 呈现与内存

Intel UHD 在 714 × 300 预乘 BGRA 窗口上接受三缓冲 `FLIP_DISCARD`，回读 `SwapEffect=4 BufferCount=3 AlphaMode=1`。产品使用 `Present(1, 0)`，只在设置根 visual 后提交一次 DComp 事务。该 API 文档要求 `FLIP_SEQUENTIAL`，驱动明确拒绝 DISCARD 描述时保留三缓冲并使用 SEQUENTIAL。[Microsoft 的交换链创建约束](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgifactory2-createswapchainforcomposition)

在一次连续动画内，令 ΔP、ΔR 分别为相邻有效样本的 `PresentCount`、`PresentRefreshCount` 增量。覆盖层的 `miss >=` 累加 max(ΔR−ΔP, 0)，`skip >=` 累加 max(ΔP−ΔR, 0)。跨多个提交的样本可能掩盖中间互相抵消的重复与跳跃，两者均为下界。每段从新提交的显示样本开始，空闲、DISJOINT 与设备重建会断开基线。覆盖层无有效样本时以 `est. miss` 标出 CPU 提交间隔估算。[DXGI 帧统计字段](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ns-dxgi-dxgi_frame_statistics)

| Release 动画阶段 | 活跃期提交 fps | 采样 ΔP / ΔR | 阶段 miss / skip |
|---|---:|---:|---:|
| 默认，展开 | 162.31 | 111 / 113 | 23 / 21 |
| 默认，收起 | 163.30 | 87 / 88 | 14 / 13 |
| 全程开启 `--stats`，展开 | 163.64 | 113 / 116 | 23 / 20 |
| 全程开启 `--stats`，收起 | 161.55 | 87 / 88 | 12 / 11 |

默认轮与统计轮的 CPU `missed_periods` 分别累计 4 和 3。默认轮的 Expanded-M 截图为第 177 帧，包含悬停阶段后累计为 `miss >=33`、`skip >=28`。旧版双缓冲 `Present(0)` 在展开阶段也曾得到相同的起止 ΔP 和 ΔR，内部仍记录到额外刷新。

两种模式另各复测三轮。默认展开为 156.96–162.29 fps，每轮 miss 16–25、skip 14–18。开启覆盖层后展开为 158.15–163.64 fps，每轮 miss 20–21、skip 15–18。三缓冲没有出现稳定的半帧率，重复与跳帧在所有复测中都存在。

独立交换链探针以 `SyncRefreshCount/SyncQPCTime` 测得 165.02 Hz。两轮中 44 个 ΔP=1、ΔR≥2 的样本均可追溯到至少提前一个刷新周期就返回的 Present。另六轮共提交 1,260 帧，其中 169 个同类样本的 D3D11 EVENT 均在对应 DXGI 刷新时刻至少 12.069 ms 前观察到 Draw 完成。每帧提前 Flush、等待缓冲区信用、调整合成器节拍相位均未稳定消除跳跃。Media 查询报告 COMPOSED 模式，复用了相同计数。本机 DWM 的 `cRefresh` 在相隔微秒的查询间就会递增，不适合用作刷新门控。DWM 的实际锁存时刻与面板扫描仍缺独立测量。主屏原生分辨率提供 60 和 165 Hz。PresentMon 2.6.1 启动 ETW 返回 `access denied`。**144 Hz 全程无丢帧的退出条件仍开放。**

首次绘制统计内容时才分配 D2D 离屏纹理及 DirectWrite 资源。关闭统计，10 次预热后再做 50 次可打断展开与收起，进程 PrivateUsage 前后均为 49,008,640 字节，两个端点均为 276 个句柄。空闲内存另按[架构预算](../ARCHITECTURE.md#目标与预算)测量。

截图与空闲测试可用 `cargo run --release -p island --features dev-tools -- --dump-frames target/phase0-screenshots --idle-seconds 600` 复现。命令从后备缓冲回读各场景并核对空闲期前后的累计帧号。本轮另行运行 600 秒空闲探针，实测 600,003 ms 内帧号保持 263，增量 0，进程 CPU 为单核的 0.0000%。
