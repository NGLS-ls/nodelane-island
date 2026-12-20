# 架构

> 术语以 [GLOSSARY.md](../GLOSSARY.md) 为准；视觉与动效数值以 [design/visual-and-motion.md](design/visual-and-motion.md) 为准；为什么这样选见 [adr/](adr/)。

## 一句话

面向 **Windows 11 和 Windows 10 22H2（Build 19045）x64** 的单实例 Rust 宿主，按需启动独立的偏好进程。**UI 线程**只做窗口、布局、弹簧动画和绘制。每个**插件**独占一个 LuaJIT VM 和一个带 Win32 消息泵的 OS 线程，只产出声明式的 **Activity、Alert 和 Transient 快照**。两者通过有界合并消息通信，不共享可变状态。

## 目标与预算

| 指标 | 预算 | 如何验证 |
|---|---|---|
| 空闲（无动画） | 0 帧/秒，CPU < 0.1%，无轮询定时器 | Process Explorer / ETW 观察 10 分钟 |
| 动画帧 | UI 线程 CPU p99 < 2 ms（4K@200%），Rust 侧稳态逐帧零堆分配（文本布局与解码位图按内容缓存） | `tracing` span + 自带帧统计覆盖层 |
| 刷新率 | 跟随所在显示器（60–240 Hz），无丢帧 | PresentMon |
| 冷启动 | 进程启动到 Island 可见 < 300 ms（插件异步加载） | 屏幕可见像素或合成器呈现时间，不能用建窗或插件日志替代 |
| 宿主私有内存 | Release、0 插件：启动空闲 < 40 MiB；预热后空闲 < 48 MiB | 首次打开偏好前、连续开关 6 次并关窗静置 60–90 s 后，分别记录进程 `PrivateUsage` |
| 插件内存 | 每个插件 VM 基线 < 2 MB | VMMap |
| 插件到屏幕 | 快照到达后 ≤ 1 帧开始过渡 | 帧统计覆盖层 |

## 分层与 crate

```
crates/
  island-core/    纯逻辑，零 Windows 依赖，任何平台可 cargo test
                  Activity、Alert 与 Transient · Channel 策略 · Arbiter · View 树 · 布局 · 弹簧 ·
                  场景差分与迁移 · 多 Blob 几何、附着展开与拖动脱离/融合 · 偏好值契约与校验
  island-script/  mlua + LuaJIT：插件包与安装记录、插件发现、Header 与 Channel 解析、每插件线程、
                  Lua 表 ↔ View / 偏好页转换、island.http、island.secrets、热重载、Safe Mode、island.h ABI
  island-win/     Win32 窗口 · DirectComposition · D3D11/D2D/DirectWrite 渲染 ·
                  输入与命中测试 · 显示器/DPI/前台窗口检测 · 偏好进程通信与同源离屏预览
    preferences/  island-preferences.exe：GPUI 窗口、系统文件选择器、预览栅格化
  island/         宿主：组装、托盘、NodeLane Island 插件与偏好、商店、配置、Placement 持久化、单实例、日志
                  ZIP 更新程序 island-updater.exe：交接、逐文件更新和中断恢复
                  独立作者工具 island-cli.exe：登录、打包、发布与源端下架
sdk/
  lua/               LuaLS 类型声明（含 island/http.d.lua）、呈现与表单模块
  include/island.h   原生模块回调宿主的 C ABI
```

依赖方向：`island → island-win, island-script → island-core`；`island-preferences → island-win, island-core`。`island-win` 与 `island-script` 互不依赖。宿主独立构建和测试。插件及其原生模块使用公开契约，各自随包交付（[ADR-0015](adr/0015-self-contained-plugins.md)）。

**接缝（seam）**：

- `island-core::TextMeasurer` trait：布局需要测量文本；生产实现是 DirectWrite（在 `island-win`），测试实现是等宽假实现。
- `island_core::Stage::advance`：宿主传入帧间隔与当前时间；测试中可手动推进。
- `island-script` 的 `PluginHost` 接收 `PluginEvent`、输出 `HostCommand`。`Supervisor` 协调生命周期与重载，`PluginRouter` 路由动作、订阅诊断和打开偏好会话。均可无头集成测试。

## 线程模型

```mermaid
flowchart LR
  subgraph UI["Island UI 线程"]
    pump["Win32 消息泵"] --> arb["Arbiter"]
    arb --> layout["布局 + 差分"]
    layout --> spring["弹簧推进"]
    spring --> render["D3D11 SDF 外形 + D2D 内容"]
    render --> dcomp["DirectComposition 提交"]
  end
  subgraph P1["插件线程 ×N（每插件一个）"]
    vm["LuaJIT VM"]
  end
  subgraph S["原生模块自建线程"]
    winrt["系统事件订阅"]
  end
  S -- "IslandApi::post" --> P1
  http["共享 HTTP 传输线程（按需）"] -- "PluginEvent（异步完成）" --> P1
  notices["Windows 通知后台线程（按需）"] -- "PluginEvent（通知变化）" --> P1
  P1 -- "HostCommand（按发布标识合并）" --> UI
  UI -- "PluginEvent（点击/展开/结束回执）" --> P1
  prefs["偏好进程（按需）"] -- "匿名管道：命令" --> service["宿主偏好后台服务（按需）"]
  service -- "不可变快照" --> prefs
  service -- "PluginEvent（会话/动作/预览）" --> P1
  P1 -- "页面/预览" --> service
  service -- "宿主偏好与托管项" --> writer["配置写入线程"]
  P1 -- "Settings 与实体草稿" --> writer
  writer -- "PluginEvent（Settings）" --> P1
```

规则：

1. **UI 线程从不执行 Lua、从不做文件/图像解码等阻塞工作**。`ui.image` 和 `ui.avatar_group` 的图像（文件、字节流、`HICON`）与备用源均在插件线程经 WIC 解码并预缩放到不可变的预乘 BGRA 缓冲 `Arc<DecodedImage>`。[图像资源](plugin-api/views/content.md#图像资源)持有原图供复用和取色，静态滤镜在插件线程按设计尺寸处理。每插件按来源、纹理尺寸和效果参数弱缓存，原图与派生纹理共用预算。UI 线程只上传 GPU 纹理并按实时内容框采样。商店网络请求、验签、解包和图片解码在后台完成。
2. **一个插件 = 一个 VM = 一个带消息泵的线程**。插件线程阻塞在 `MsgWaitForMultipleObjectsEx` 上，同时等待有界合并 `PluginEvent` 通道、`island.wait(handle, fn)` 注册的内核句柄以及 `QS_ALLINPUT`（分发 Win32 消息），使 FFI 下的 `SetWinEventHook(OUTOFCONTEXT)`、隐藏消息窗口、`RegNotifyChangeKeyValue` 等均无需轮询即可工作。插件写同步阻塞代码只会卡住它自己。
3. **双向有界合并邮箱**：快照按标识合并，不能跨越撤回、重载等控制消息。插件普通队列上限 256，保护 Settings、[系统通知变化](adr/0016-system-notifications.md)、HTTP 完成通知、偏好会话切换和已接收的偏好动作。同一插件代次的 HTTP 完成通知可合并，各请求的结果独立保留。偏好动作自身积压到上限时拒绝新动作并撤销会话，防止用旧输入保存。合并的 Settings 和 Presentation 按末次投递排序。每个在途 Alert 只接受当前代次及版本的首个结束回执，发布线程预留空间，插件按投递顺序与普通事件合并消费。回执不会挤出点击或彼此覆盖。
4. **跨线程进入 Lua 只有一条路**：向插件线程的通道投递 `PluginEvent`。原生代码通过 `island.h` 的 `IslandApi::post` 投递；LuaJIT FFI 回调绝不能在其他线程被调用。

## 帧循环

- 平时 UI 线程阻塞在 `MsgWaitForMultipleObjectsEx` 上：等 Win32 消息或插件快照的事件句柄。**没有动画就没有帧。**
- 有活动弹簧、可见的不确定进度、循环滚动画布或需要连续采样的墨迹时等待[合成器节拍](adr/0001-windows-only-native-rendering.md)（Win11 原生时钟，Win10 用 `DwmFlush`），每轮分别消费最多 64 条邮箱输入和 64 条 Win32 消息（退出优先），再推进闭式解析弹簧、插值布局、绘制并调用 `Present(1, 0)`。有余量时保留事件或消息唤醒，不等生产者停下。弹簧静止且无连续变化时退出动画循环。
- [时钟快照](plugin-api/views/progress.md#时钟快照与进度绑定)以插件线程创建时的单调时间为基准，与 UI 共用进程原点。进度绑定按帧时刻采样，经过消息合并或恢复可见时直接定位；偏好预览跨进程前冻结读数。单行自主滚动单独累计可见时间。低速读数、起止停留和逐段变色通过 `Stage::next_deadline` 唤醒，`clock:at` 在插件消息泵使用同一基准反算单次到期时间。
- 转场全部由宿主的弹簧完成，可随时打断并从当前速度续接（见 [ADR-0004](adr/0004-host-owns-all-animation.md)）。不确定进度与循环滚动画布按合成帧间隔推进。画布按指定周期平移与裁剪预录图元，只使可见内容所在簇重绘，不新增定时器。降低动态效果默认跟随系统 `SPI_GETCLIENTAREAANIMATION`（Phase 4 支持在 `NodeLane Island 插件与偏好` 中按三态覆盖：`跟随系统` / `始终降低动态` / `始终完整动效`），生效时冻结相位，复用同一套弹簧管线，切换为快响应临界阻尼预设（`0.12 s / 1.00`、`k_meta = 0`、无缩放与模糊）。

## 渲染管线

D3D11 设备以 `D3D11_CREATE_DEVICE_BGRA_SUPPORT` 创建，使用 `DXGI_FORMAT_B8G8R8A8_UNORM` 与预乘 alpha（`DXGI_ALPHA_MODE_PREMULTIPLIED`）FLIP swapchain：

1. **离屏内容（Direct2D + DirectWrite）**：将各 **Slot** 的 View 绘制到离屏预乘纹理。DirectWrite 复用排版，按当前字号绘制并对齐基线；换字单层淡入，滚动数位按行高错开。高斯模糊只用于非文字图元。
2. **SDF 外形与合成（D3D11 像素着色器单次 pass）**。每簇绘制一个全屏三角形，解析评估至多 8 个 **Blob** 的 `L2` 胶囊、圆或 `L_n` 连续曲率超椭圆。正宽耦合边以 `smooth-min` 融合，已连接的 Blob 在深重叠处以零宽边取精确并集。没有耦合边的分量按 Z 序叠放。着色器计算双层环境阴影与物理 `1px` 内切描边，将离屏内容纹理乘以实时 SDF 覆盖率后合成到 swapchain 后备缓冲。[ADR-0010](adr/0010-seamless-multi-segment-fusion.md)
3. **提交**：渲染窗口带 `WS_EX_NOREDIRECTIONBITMAP`。每簇一条三缓冲 swapchain 挂在各自的 DirectComposition visual 上，尺寸为簇包围盒加出血区并按 64 物理像素分桶。[形变期间固定画布原点](adr/0010-seamless-multi-segment-fusion.md#渲染输入与持久化)，整簇平移只改 visual 的整像素偏移，静止的簇不提交。全屏三角形每帧覆盖整个后备缓冲，使用 `FLIP_DISCARD`，驱动明确拒绝此描述时回退到三缓冲 `FLIP_SEQUENTIAL`。

全幅背景在正文下方单独合成，按所属展开体的实时 SDF 裁剪。收起时停滚，沿用合成帧时钟淡出。

GPU 设备丢失（`DXGI_ERROR_DEVICE_REMOVED/RESET/HUNG`）时整条管线重建，布局/弹簧状态来自 core，位图从 CPU 侧 `Arc<DecodedImage>` 重新上传，渲染层无独占状态。

## 窗口与输入

- **Dock** 默认跟随光标，也可跟随前台窗口、跟随主屏或固定在指定显示器（按接口路径或设备名摘要标识，离线暂回主屏，接回恢复）。`DockPosition` 独立选择八个预设、沿边万分比或任务栏侧别，默认上中。**Detached Blob** 留在各自的停放屏幕。**Transient** 首发时记录指针所在屏幕和物理点，按需使用同一 UI 线程上的非激活窗口对，独立核对该屏工作区、DPI 和全屏状态，不参与吸附。
- [双窗口分离](adr/0006-split-render-and-input-windows.md)：渲染窗口以 `WS_EX_LAYERED | WS_EX_TRANSPARENT` 跨进程穿透，覆盖虚拟桌面，按簇使用所在屏的缩放。[输入窗口](adr/0010-seamless-multi-segment-fusion.md)只接收各屏工作区内可交互 Blob、它们之间的液桥和菜单上的输入；在任务栏内只接收各自实测空隙内的 Dock 或 Detached Blob 本体，在外部桌面顶栏上只接收贴顶 Dock 及其吸收展开体。输入窗的窗口矩形只包住当帧可交互像素行的外接矩形，随交互轮廓收紧，避免截图工具的窗口识别把透明工作区当成整屏窗口；`screenshot_hide` 只负责捕获像素亲和性，两者互不替代。
- **底部任务栏**：MTA 后台线程通过 UI Automation 批量读取控件边界，拖动或停靠期间订阅结构和几何变化，合并成最新快照交给 UI。宿主只在空隙内布局。[可选扩展](../scripts/taskbar/README.md)以未显示的标记窗口为占位请求，在 Explorer 内调整按钮组边距；宿主仍以实测结果为准。
- **避让关闭按钮**：默认开启。仅在开启且 Dock 停靠在没有外部桌面顶栏的顶边时采集。前台与已跟踪窗口的移动、可见性变化先在 UI 线程读取 DWM 标题栏按钮边界并平移既有快照，再由按需启动的独立 MTA 线程合并 `100 ms` 内的窗口变更，受限读取顶部标签栏关闭按钮。标签栏订阅结构、位置、可见性、选中和启用变化，静默 `230 ms` 后复核已订阅窗口，连续变化时限时采样并在结束后复核。不监听窗口标题，不轮询。收起的 Compact 留出 `6 DIP` 间距向右寻找空位；本行放不下时，越过本行最先让出空间的按钮下沿，从原横坐标重新向右找。原位恢复安全 `1 s` 后归位，不改写 `DockPosition`。停用时撤销订阅并取消临时落点。
- 前台窗口切换、重新显示或解除隐藏时，复用前台窗口通知核对普通前台窗口与外部桌面顶栏的实际 Z 序；外部顶栏持有前台焦点或展开弹出面板期间暂不抢层，待其交互结束并确认错序后，按渲染窗、输入窗、临时岛的顺序无激活地恢复置顶。
- 运动与静止均在物理像素中心按 SDF（`d ≤ 0`）命中，按簇缓存轮廓，像素并集不变时复用已安装的区域。退场 Blob 及其液桥只参与绘制，从收起首帧起交还外圈点击。拖动期间持有 `SetCapture`，不逐帧更新区域，`WM_CAPTURECHANGED` 视为在当前位置松手。
- `Hidden` 态：收起弹簧静止后直接 `ShowWindow(SW_HIDE)`，唤醒前 `ShowWindow(SW_SHOWNA)`。
- 需要检测展开体或临时岛外部输入时，专用线程安装 `WH_MOUSE_LL` 并订阅外部 WinEvent。移动消息合并，鼠标按下与窗口交互分别投递，监听结束后一并卸载钩子。只接受可见外部窗口自身的事件，菜单还可由其菜单或系统菜单对象报告。捕获、移动尺寸和菜单事件的窗口进程必须与光标下根窗口的进程相同。前台激活要求顶层窗口，两者进程不同时再核对当前前台窗口。
- UI 线程按当帧轮廓和该点的实际窗口判定岛内外。岛外按下立即收起用户展开的 Activity。阅读保护区内忽略外部窗口交互，保护区包括锚点与展开体的容错框，以及指针尚未移开时的原触发点。单独显示 Alert 时不安装岛外输入钩子，悬停由输入窗跟踪。岛外按下、导航失焦和外部窗口交互都不结束 Alert。
- 黑条唤出、精简单元预览和可选的停留展开共用一个[停稳计时](design/visual-and-motion.md#3-pc-交互规范)，独立于悬停浅底。只由自由移动启动，跨目标或超出起点半径重新计时。与按钮长按共用消息泵已处理到的时间，避免绘制时钟先于队列中的取消消息触发动作。
- 只在输入窗内移动、按下或滚动时订阅一次 `TME_LEAVE`。释放捕获、区域变化或收到 `WM_MOUSELEAVE` 后复核当前光标；此时 `WindowFromPoint` 命中不代表鼠标已进入，立即重挂可能使离开消息循环投递。没有跟踪时普通胶囊清除悬停，用户展开的 Activity 和更多合并 `EVENT_OBJECT_LOCATIONCHANGE` 的 `OBJID_CURSOR` 事件，覆盖低级钩子未收到移动的阅读保护区。指针静止时不轮询。越出容错框后只等待 `450 ms` 收起期限，到期复核一次。
- Island 的普通指针交互和自绘紧凑菜单不激活窗口（`MA_NOACTIVATE`）。活动快捷键和 `ctx:expand` 复用单击展开路径，不启动键盘导航。指针首次移入阅读保护区后才开始处理移出收起，岛外按下始终可关闭。正文编辑框保留单击时的自动聚焦规则。
- [快捷命令](plugin-api/commands.md)以宿主 ID、`插件ID.命令ID@来源` 或 `插件ID.activity@来源/转义后的活动ID` 持久化。Lua 顶层成功后，输出邮箱发布本代自定义操作和已有 Activity 的目标表。增删活动同步更新目标表，内容刷新不变更路由，退役时整表撤销。Transient 的单次发布不生成绑定。Island 消息泵独占 `RegisterHotKey`，仅为有效且启用的项注册。前台偏好窗录制期间，已注册键按录制序号经快照回传，不触发命令。
- 录制序号和截止时间保存在宿主输入窗。对比 `WM_HOTKEY` 入队时间，丢弃录制取消后才到达的按键；偏好进程异常退出也由宿主结束录制。
- 改绑先预注册新键，内部重新分配复用现有注册。写入线程复核完整绑定、组合键唯一性与目标声明，自动入口须在受理时仍有对应活动。整批立即原子写盘，成功后才切换路由、释放旧键；外部修改或写盘失败时撤销预注册，不延迟重放旧确认。静态操作可离线设置，仍检查系统占用，插件恢复前不持有注册。
- 后台操作随代次经 `StageEvent::Command` 投递至本插件消息泵。`ctx:expand` 的权限限于回调作用域，回调成功且目标仍有效才投递。目标快照先于展开请求，窗口线程再核对代次、最近一次触发、前台窗口和仲裁策略。自动生成的活动入口由宿主直接切换，不经过 Lua。
- 用户激活[正文编辑框](plugin-api/views/content.md#正文编辑框)后，输入窗临时挂载[分层编辑子窗口](adr/0006-split-render-and-input-windows.md)，仅对它翻译字符消息。此时卸载岛外输入钩子，以实际失焦区分切走和点击候选窗。`EN_CHANGE` 回到消息泵后采样草稿和选区，修复异常换行和残缺的代理对，只投递已订阅的事件。结束时补读最终值。
- `TextEditor` 按 Activity、Key 和文档代次投递。`set` 按实际发布顺序续接同 Key 的代次，包括 `view` 重入更新；切换文档、撤回重建或重载后重新分配。编辑通知独立排队，与普通动作共享序号。通常仅合并相邻的同文档、同类草稿、选区或提交。历史达到 256 条后优先淘汰选区和聚焦通知，再按组淘汰已有更新值的正文通知及依赖它们的动作。每篇在场文档保留草稿、提交、确认、取消和失焦各自的最新值及其前置通知。
- Per-Monitor-V2 DPI；处理 `WM_DPICHANGED`、`WM_DISPLAYCHANGE`、显示器热插拔、`TaskbarCreated`（Explorer 重启）、睡眠唤醒。
- **事件驱动前台检测**（零轮询）：复用 `SetWinEventHook` 与 AppBar 通知 `ABN_FULLSCREENAPP`。先核对前台窗口覆盖范围及 `SHQueryUserNotificationState`，未全屏再看 `WS_MAXIMIZE` 和所属显示器。仅在对应开关开启且名单非空时查询进程映像名，无法识别按未匹配处理。策略修改时重采样；Stage 统一防抖。命中白名单按普通窗口处理，否则全屏进入 Hidden，最大化只收起工作区内的 Dock。

## 发布与仲裁

显示模型见 [ADR-0008](adr/0008-display-model-channels-attached-expansion.md)。插件发出的命令：

- `HostCommand::Upsert(ActivitySnapshot)` / `HostCommand::End(id)`：快照包含所属 Channel、Priority、[活跃状态](plugin-api/publication.md#activity)、强调色和各 Presentation 的 View。插件可自行排版或使用[呈现令牌](design/plugin-presentation.md)。`island.presentation` 通过 `package.preload` 在首次 `require` 时由插件 VM 编译，源码与 LuaLS 共用；桌面只接收普通 View。
- `HostCommand::Alert(AlertSnapshot)` / `HostCommand::Dismiss(id)`：Alert 带所属 Channel、`duration`、`ttl` 和 View。
- [Transient](plugin-api/publication.md#transient) 复用 Activity 渠道与 View。`HostCommand::Transient` 确定发布身份和锚点，`UpdateTransient` 只更新当前身份，`End` 撤回。插件邮箱为结束事件保留一个槽，优先派发并撤销同一身份尚未处理的展开，防止在关闭后才启动异步任务。

宿主回传 `PluginEvent::AlertEnded(id, revision, reason)`，仅当前版本的 Alert 接收结束原因。

core 的 Arbiter 根据发布内容、Channel 策略、Detached 分组、用户交互和系统上下文，决定锚点层与展开层。

- **Channel 策略**：插件在 Header 中声明 Channel 及其默认值，用户在 `config.toml` 中覆盖。Activity Channel 的常驻程度为 `always`、`on_demand` 或 `off`；Alert Channel 有打扰等级 `peek` / `banner` / `prominent`、`enabled` 和 `break_fullscreen`。
- **锚点层**：Dock 以[单条连续胶囊](adr/0010-seamless-multi-segment-fusion.md)承载全部未脱离的可见单元。每条胶囊独立选择方向，超长时低 Priority 单元在原位收窄为 Minimal。`peek` 占临时首单元；侧边将它或悬停读数绘制为向内的横向 Compact，复用 `BlobId::Expanded(anchor)`，不占用仲裁器的展开位。`on_demand` Activity 活跃时自动占位，其余时间可临时唤出。按需保留更多入口，全空时为 Idle。
- **展开层（全局最多一个展开体）**：抢占顺序为 `prominent` > 用户展开（含更多和 Transient）> `banner`，同级 Alert 先进先出。单击某单元时，展开体对准**该单元主轴中心**以液桥向工作区内侧附着；同一 Activity 内同一元素在该单元与展开体之间迁移，胶囊内其余单元留在原位照常实时更新。所有 Alert 都附着在 Dock 上。
- **Alert 时序**：同 `id` 原地更新，停留、排队与结束原因见 [ADR-0008](adr/0008-display-model-channels-attached-expansion.md#channel)。
- **拖动与合体**：左键拖单元撕出 Activity，左键拖单单元 Detached Blob 直接平移。右键或 `Alt`+左键整条移动，静止右键打开菜单。以指针所在屏判断吸附。Dock 松手保存边和中心比例或任务栏侧别；Detached Blob 优先与 Dock 或另一静止 Detached Blob 按目标主轴合体，其次吸附，最后自由停放。Alert 不可拖动。几何与时序见视觉规格 2.6 节。
- **Placement**：按停放顺序持久化每组的显示器标识、工作区归一化坐标 `(fx, fy)`、可选吸附边 `edge`、任务栏标记 `taskbar` 及其内部有序 `ActivityId` 列表，由持久化线程读写 `%LOCALAPPDATA%\Island\state\placement.toml`。每次松手或融合时立即写入一次，UI 线程只投递消息。无 `edge` 时自由停放；无屏幕标识或原屏离线时回退到主屏，接回原屏可恢复；合入 Dock 即清除其 Placement。
- Activity 默认单击展开，可在[偏好](design/preferences.md#布局与导航)中开启「鼠标停留时展开」。切换同胶囊内的单元时，展开体水平移动；单击已展开单元、点击外部或移出后收起。单击 Idle 和 Dock 滚轮共用按需候选和顺序。Dock [更多](design/visual-and-motion.md#31-dock-按需唤出与更多)在实际折叠项后补入未显示的按需项，逐行展示真实 Compact。点行正文切入 Dock 并直接展开。
- [滚动正文](plugin-api/views/content.md#滚动正文)按发布身份、插件代次与 Key 区分文档，以首行字节位置和行内进度恢复阅读位置。先索引显式换行，在快照同步或输入时由 DirectWrite 精排当前视口、目标视口与弹簧行程。远跳分批处理，绘制复用行布局，静止零唤醒。

## 插件运行时

公开接口见[插件 API 参考](plugin-api/index.md)。架构层面的要点：

- **LuaJIT 动态链接与统一 CRT**：`island.exe`、`lua51.dll` 与插件 C 模块统一使用动态 UCRT（`/MD`）并共享同一份 `lua51.dll`，防止双 Lua 运行时或跨模块 `FILE*` 崩溃（[ADR-0002](adr/0002-luajit-dynamic-lua51-dll.md)）。
- **受管加载**：正式模式仅按安装记录加载。商店、随包初装与本地导入共用[插件检查](design/updates-and-store.md#客户端插件检查)。启动时默认自动更新符合条件的同签插件，支持逐项或批量手动更新。签名公钥指纹用于隔离凭据。
- **安装生效**：[安装记录的原子替换](adr/0014-managed-plugin-installations.md)是唯一生效点。下载、验签、解包或写入失败时明确报错，原记录有效，旧版继续运行。替换成功立即热重载，保留停用及 Safe Mode 状态。新版初始化失败仍保留新版，按运行诊断和重载流程处理。
- **开发源码**：仅 Debug 或 `dev-tools` 构建显式传入 [`--dev-plugins DIR`](plugin-api/runtime.md) 时加载并监听指定目录的源码。同 ID 受管插件优先。
- **无条件信任**：VM 用 `Lua::unsafe_new_with(StdLib::ALL, …)` 创建，`ffi`、`debug`、`io`、`os`、`package.loadlib` 全开；不做沙箱、不做权限弹窗（[ADR-0003](adr/0003-trusted-in-process-plugins.md)）。
- **内置 HTTP**：`island-script` 通过 `package.preload` 向每个 VM 注册 [island.http](plugin-api/http.md)，首次 `require` 时加载。所有插件共用一条按需启动的 libcurl 传输线程，无需额外网络 DLL 或子进程。[代理](plugin-api/http.md#代理)、代理凭据和超时按请求生效。同步调用只阻塞发起请求的插件线程。异步结果由原代次的插件线程回调，取消或卸载后丢弃。
- **模块查找**：`package.cpath` 只查当前插件的本代影子目录，见[装配 DLL](plugin-api/native.md)。宿主直接拼接 Windows 路径，避免 LuaJIT 把目录中的 `;` 和 `\\?\` 当作搜索模板。每代插件将目录内的 DLL 按相对路径复制到 `%LOCALAPPDATA%\Island\shadow\<plugin>\<gen>\`，通过激活上下文和 `LOAD_WITH_ALTERED_SEARCH_PATH` 隔离同名依赖。`island.native()` 指向本代影子目录，原目录可随时重新编译。
- **健壮性代替安全性**：
  - 顶层加载及执行失败会停用该代。运行中普通 Lua 错误只终止当前回调，首次通过 `host` Channel 发出诊断 Alert；预览失败只在本卡反馈。预览和凭据错误使用固定摘要。Windows x64 下 LuaJIT 捕获的[原生异常](plugin-api/native.md)按解包后的完整裸错误值判定，不匹配堆栈子串。
  - **无分配崩溃归因**：异常处理程序使用预先打开的状态文件句柄（零堆分配），优先用 `GetModuleHandleExW(FROM_ADDRESS)` 反查故障指令地址所属模块——若路径落在 `shadow\<plugin>\` 下则直接归因给该插件（因此**原生模块自建后台线程**上的崩溃也能准确归因），否则回退查固定容量的 `线程 ID → 插件 ID` 表。
  - **Safe Mode**：下次启动（用户重开或开机自启）若发现残留初始化标记或崩溃归因记录，本次会话隔离对应插件并发 Alert 提示。启动健康窗和重试规则见[失败恢复](plugin-api/runtime.md#失败后如何恢复)。
  - **看门狗与卡死放弃**：计时边界见[加载与事件](plugin-api/runtime.md)。先备齐新代影子目录，同批退役通知后共享 1 秒截止时间。正常卸载在插件线程内执行 `unload` 回调与 `lua_close`，按退出顺序交接。整批交接后再清理已退出代次的影子目录，重试不延长截止时间。超时**放弃（泄漏）卡死线程与 VM**，影子目录留到进程退出后清理。LuaJIT trace 无法从外部安全打断，不能强杀线程或跨线程调用 `lua_close`。
- **无闪烁热重载**：Activity 首次失去发布者时设置 1 秒宽限期，重复重载不延长。新一代在期限内发出同 `id` 快照即原地平滑过渡；超时未重发的 Activity 自动结束。

## 配置与目录

| 路径 | 内容 |
|---|---|
| `%APPDATA%\Island\config.toml` | 全局设置、顶层 [plugin_sources](design/updates-and-store.md#插件商店)（缺省预填官方源，接受空数组）、[notification_sources](plugin-api/notifications.md)（缺省用订阅声明的默认值，`"*"` 开启全应用订阅，空数组关闭）、`[plugins.<id>]`（`enabled`/`priority`）、`[plugins.<id>.channels.<channel>]` Channel 策略覆盖与 `[plugins.<id>.settings]` 设置覆盖 |
| `island.exe` 同级 `plugins\` | 发行方通过 `-Plugins` 选配的 `.island`，只用于初次导入 |
| `%LOCALAPPDATA%\Island\packages\` | 受管插件文件与安装记录 `index.toml`。仅 `current` 保存签名公钥；卸载后记录只保留 ID 标记、代次和退役清单 |
| `%LOCALAPPDATA%\Island\updates\` | 用户主动下载并校验的[宿主更新包](design/updates-and-store.md#应用升级)及 ZIP 更新程序运行副本，更新完成后可删除 |
| `%LOCALAPPDATA%\Island\logs\` | `island.log` 与上一轮 `.1`，各最多 4 MiB。写线程接收最多 512 条、每条正文最多 16 KiB；不可写时保留插件内存诊断，在「关于 → 诊断与文件」提示，不影响启动或 Safe Mode 归因 |
| `%LOCALAPPDATA%\Island\state\` | Safe Mode 标记、`placement.toml`（Detached Blob 的 Placement）、`credential-cleanup.toml`（正常退出时尚待清理的凭据槽与版本）及最近自报 Priority 等运行态缓存 |
| `%LOCALAPPDATA%\Island\shadow\` | 原生 DLL 影子拷贝 |
| Windows 凭据库（CredMan / DPAPI） | `island.secrets` 按[来源和插件 ID](plugin-api/preferences/storage.md)隔离，访问锁内复核代次。作者工具另存各源 API 密钥和默认 Ed25519 签名身份。凭据不写入 `config.toml` |

## NodeLane Island 插件与偏好

- 托盘、紧凑菜单、宿主 Alert、快捷键和二次启动（含双击 `.island`）都向同一窗口投递打开目标。首次打开才启动同目录的 `island-preferences.exe`。六个一级页面、商店浮层与已安装插件详情共用 [GPUI 组件](design/preferences.md)；关窗退出偏好进程，宿主释放服务订阅、偏好会话和请求。
- 后台服务同时等待命令、诊断、选中插件的页面和预览事件。快照携带已处理的末条命令序号；托管 Settings 每键只保留最新的待确认值，避免旧快照覆盖连续编辑。诊断生产者只置位，列表只取摘要；选中详情才读取待保存的 Settings、查询凭据状态并格式化日志。页面和预览回包共享 `Arc<[Plugin]>`。仅在安装记录与加载状态完整且无错误时允许清理 Placement。离线 `@icon` 在服务线程复用 WIC 解码。
- 全局渠道、全屏穿透计数及总览只纳入正在运行的插件（含告警）；离线治理保留在插件详情。可见卡片在原 VM 线程独立请求 `preview`，无需挂载插件偏好页。后台服务通过独立 Stage 与桌面 SDF 渲染并读回静态快照；手动试发另行请求并交给桌面 Arbiter。
- 偏好窗口打开且静止时要求 0 新增绘制，单独计量官方 Windows 后端的垂直同步唤醒。关窗释放后端，桌面 Island 的空闲预算和零唤醒约束照常执行。
- 紧凑菜单和窗口共用后台配置写入器。刷新宿主策略时叠加已接受的未落盘编辑；普通 Settings 按 `120 ms` 节流推送，插件处理后才刷新预览，`400 ms` 防抖保注释差分写盘。外部编辑触发配置刷新，语法错时保留上次有效值并锁定写回。
- `p.subview` 草稿只在显式 `ctx.config.commit` 时合并校验，凭据与 TOML 分流，文件发布失败时恢复凭据。实体删除的 `5 s` 撤销期由写入线程管理，独立于偏好窗口。清理失败等下次成功刷新配置再试；正常退出仅结转来源、插件 ID、槽名、凭据版本和期限，下次启动取得 Header 后再复核。见[两层契约](adr/0011-plugin-preferences-two-tier-contract.md)与 [GPUI 窗口](adr/0013-gpui-preferences-window.md)。

## 测试策略

| 层 | 方式 |
|---|---|
| `island-core` | 弹簧收敛且可打断续接、布局不越出 Slot、Arbiter 决策确定、两层仲裁与 Alert 抢占、显式 Key 迁移、拖动脱离/融合阈值与 Placement 钳制、静止 Blob 互不重叠 |
| `island-script` | 无头集成测试：加载 `tests/fixtures/plugins/*`，断言产出的 `HostCommand` 序列；覆盖错误恢复、热重载、Safe Mode |
| `island-win` | 离屏渲染到 WIC 位图做黄金图比对（容差比较）；外形 SDF 与文本基线必测 |
| 整机 | [docs/qa-checklist.md](qa-checklist.md) 手工清单：多显示器、DPI 切换、全屏、睡眠唤醒、Explorer 重启、设备丢失 |
