# 显示模型：Channel、打扰等级与附着展开

插件发布什么、用户允许怎样被打扰、此刻显示什么，分别由插件、用户和宿主 Arbiter 决定。

## Channel

插件在 Header 的 `==Channels==` 块中静态声明 **Channel**，宿主无需执行插件即可读取。每个 Channel 是一类 Activity 或一类 Alert；同一插件内 Channel 名唯一，不区分种类。插件运行时用 `channel` 字段引用 Channel，用户在 `config.toml` 中逐项覆盖。

- 没有声明 Channel 的插件，隐含两个 Channel：名为 `default` 的 Activity Channel（`resident = "always"`），以及名为 `alert` 的 Alert Channel（`level = "banner"`）。
- 引用未声明的 Channel 时，按同种类的隐含 Channel 处理，并记 `warn` 日志，不拒绝。
- 宿主自身发出的提示（插件出错、Safe Mode 停用、看门狗）走保留的 `host` Channel，等级为 `banner`。

**Activity Channel 的常驻程度 `resident`：**

- `always`：参与 Dock 仲裁，在 Dock 胶囊内占据一个**单元**；也可以单独拖出成 Detached Blob，或与其他 Detached Blob 无缝融合（[ADR-0010](0010-seamless-multi-segment-fusion.md)）。
- `on_demand`：插件在每次 [Activity 发布](../plugin-api/publication.md#activity)时声明 `active`（默认 `false`）。活跃项自动参与 Dock 仲裁，不占临时轮换位置，不触发展开。Hidden 时不显示，恢复后按最新快照判断。已脱离的 Activity 保持 Placement。
  - 其余项可由单击 Idle、滚轮轮换或从[更多](../design/visual-and-motion.md#31-dock-按需唤出与更多)打开，作为临时单元进入 Dock。指针离开 Dock `3 s` 后，或用户再次滚轮时，滑出归还。显示期间可以拖出，拖出后成为 Detached Blob 并获得 Placement。
  - 从活跃转为非活跃时，若用户正展开该项，转为临时单元，避免打断操作；否则退出 Dock。活跃状态不改变 Channel 策略。
- `off`：完全不显示，也不能拖出。

**Alert Channel 的属性：**

- 打扰等级 `level`：由 Channel 决定，单次调用不能改；用户可以升级或降级。
- `enabled = false` 关闭整个 Channel。
- `break_fullscreen`：只对 `prominent` 有效。用户开启后，该 Channel 的 Alert 可以穿透全屏隐藏，不能穿透手动暂停。全屏白名单应用不触发 Hidden；最大化时收起 Dock 不影响 Alert 仲裁。

| 等级 | 形态 | 停留 | 抢占与排队 |
|---|---|---|---|
| `peek` | 作为临时首单元无缝滑入 Dock 胶囊（Idle 时撑开为单单元 Compact）；该临时单元不可拖动 | 固定 `1.5 s` | 同 Channel 的新 peek 原地替换旧的。不同 Channel 的 peek 排在当前 peek 之后。存在展开体时直接丢弃，不排队 |
| `banner` | 附着在 Dock 上，展开为插件选择的 S/M/L 档 | 默认 `3 s`，悬停时暂停，移出后至少保留 `450 ms` | 遇到用户展开或另一个 banner 时，按先进先出排队。`ttl`（默认 `10 s`）从首次入队起算，不会重置，超时作废 |
| `prominent` | 附着在 Dock 上的 `Expanded-XL` 档，`1px` 内描边改用强调色 | 等待用户操作，最长 `30 s` | 立即抢占用户展开和 banner：被抢占的 banner 带剩余停留时长回到队列，用户展开收起后不自动恢复。多个 prominent 之间先进先出 |

**正在显示 Alert 时用户单击：**

- 岛外按下和外部窗口交互不代表用户处理了提醒，不结束 Alert，也不重置停留时间。
- 显示 banner 时单击其他单元或其他 Blob：banner 带剩余停留时长回到队列，被单击的单元展开。
- 单击 banner 的锚点（无单元命中或再次单击触发收起区）：banner 结束，原因 `user`。

Alert 可声明整条提醒的主操作 `on_click`，无需额外按钮。点击本体或键盘激活时，主操作和 `on_end("user")` 共用同一份带发布版本的回执；点子控件或关闭不触发主操作。同 `id` 的 Alert 原地更新。同 Channel、同等级更新只重置正在显示的 `peek` 的停留时间。Alert 结束后不转为 Activity。

**结局回传 `on_end(reason)`：**

| reason | 何时 |
|---|---|
| `timeout` | 停留到期（含 prominent 的 `30 s` 上限） |
| `user` | 用户关闭、激活提醒本体或单击其中按钮 |
| `preempted` | peek 被同 Channel、不同 `id` 的新 peek 替换 |
| `suppressed` | 到达或排队期间所属 Channel 被关闭；处于 Hidden 且不符合全屏穿透条件；peek 到达时已有展开体 |
| `expired` | 排队超过 `ttl` |

插件自己调用 `dismiss()`、或插件卸载时，不回传。

## Transient

[临时岛](../plugin-api/publication.md#transient)适用于用户在指针附近主动展开的内容。按首发时的指针位置确定锚点，保持 Dock 所在显示器和 Placement 不变。复用 Activity 渠道、档位及交互，`off` 抑制，其余策略均允许就近显示。位置、可用空间与 DPI 由宿主管理，插件无需提交坐标。

宿主同时最多显示一个临时岛，接受新发布时替换原临时岛。宿主按发布身份核对事件，已关闭或已替换的句柄无法更新下一次发布。胶囊出现时不占展开位，用户点按才触发展开，外部关闭时用 `on_end()` 通知插件。临时岛不排入 Alert 队列，不占 Dock 单元，也不进入 Placement。

快捷键绑定到持续存在的 Activity 或插件自定义操作。宿主从 Activity 发布自动生成展开入口；Transient 的一次性发布身份不作为绑定目标。快捷键展开与单击共用显示仲裁和焦点策略，不额外激活键盘导航。这样同一操作可改用不同呈现，见[从活动进入大临时岛](../design/plugin-presentation.md#从活动进入大临时岛设计方向)。

## 两层仲裁

两层各自决定一件事，互不挤占。banner 附着在正在播放的 Compact 上，音乐不必让位。所有 Alert 都附着在 Dock 上。

| 层 | 决定什么 | 抢占顺序（由高到低） |
|---|---|---|
| 锚点层 | Dock 本身显示哪些单元 | `peek` 临时首单元、`always` 单元和活跃或临时显示的 `on_demand` 单元。按需保留更多入口，全空时为 Idle |
| 展开层 | 全局唯一的展开位给谁 | `prominent` → 用户展开（含更多和 Transient）→ `banner` |

[自动隐藏停靠区](../design/visual-and-motion.md#3-pc-交互规范)只改变 Dock 的呈现。Stage 将锚点缩成紧贴所选工作区边缘的无单元小黑条，保留仲裁结果和 Placement。任何获准显示的 Alert 都在同一次布局中恢复 Dock，不改变提醒的优先级或计时规则。竖排时 `peek` 与悬停读数复用侧向附着体显示横向 Compact，仍属锚点层，展开位优先。

## 附着展开与液态迁移

Activity 默认单击展开。开启「鼠标停留时展开」后，指针在 Dock 或 Detached Blob 的单元正文[停稳](../design/visual-and-motion.md#3-pc-交互规范)也算用户展开，沿用同一展开位和阅读保护。悬停不取代已展开的 Alert、更多或临时岛。两种触发方式共用以下规则：

- 目标单元所在的 Blob 作为**锚点**。通常留在原位；若 Detached 锚点上下均放不下展开体，则在工作区内临时下移锚点，收起后恢复 Placement。
- **展开体**是另一个 Blob，从目标**单元**内部生成，对准该单元主轴中心。四边向内展开，自由停放时优先向下，放不下时向上。两者之间以常驻液桥相连（净距 `6 DIP`，耦合 `k = 20 DIP`）。
- 同一胶囊内的其余单元随锚点移动，旁边的其他 Blob 留在原位，均照常实时更新。

用户主动展开的 Activity 和 Transient 可选择 S、M、L 或 XL。XL 复用现有大尺寸几何。强调色描边、抢占和等待处理仍由 `prominent` 等级决定。Alert 只声明 S、M 或 L，以免降级为 `banner` 后仍占用 XL。

同一 Activity 或同一次 Transient 发布内，作者用相同的显式 `key` 指定迁移节点。带 Key 容器内未标 Key 的后代按相对于最近带 Key 祖先的子路径匹配。同一呈现的同一方向内，重复 Key 只有原树序第一个获得稳定身份。横竖 Compact 可按 Key 迁移，但回调分别解析。图像、符号和文本的内容均不表示身份。

展开时，同一元素从目标单元**迁移**到展开体，收起时迁回。该单元只保留未迁走的元素并随之收窄：

- 锚点仅含这 `1` 个单元（或为 Idle 胶囊）且元素全部迁走时，锚点并入展开体：Dock 展开体距所选工作区边缘 `8 DIP`，Detached Blob 上顶边锚定原锚点的顶边。
- 锚点含 `≥ 2` 个单元时不并入展开体。横排中，墨迹离开单元行后再合拢，全部迁走则临时闭合槽宽；竖排保留槽高。液桥保持连接，收起时原位流回。
- 展开体可以回弹，保留的锚点收窄时使用临界阻尼。胶囊外框、单元和留存墨迹共用形变弹簧，单侧停靠时以固定端对齐物理像素，避免中心移动带动原位内容。

几何与时序数值以视觉规格 2.6–2.8 节为准。

## Considered Options

- **整体变形（原方案）**：Compact 的上下文丢失；在 Compact+Minimal 下展开，必须先把另一个 Blob 并入。
- **锚点改为宿主统一标题栏**：丢失实时信息和液态特征。
- **要求插件在 Expanded 只写增量内容**：去重负担落在每个插件作者身上，效果也不统一。
- **按单次调用指定等级**：用户无法按类别控制打扰，而插件总有把等级调高的动机。

## Consequences

- `ActivitySnapshot` 用 `channel` 替代 `kind`。Alert 单独建模，带 `channel`、`duration`、`ttl`；等级由宿主按 Channel 策略解析。
- Arbiter 的输入增加 Channel 用户策略、Detached 集合和 Alert 队列。core 测试必须覆盖两层仲裁、抢占与排队。
- 锚点未被吸收时，Dock 展开纵向最多多占 `40 DIP`。常规 Expanded-XL 从停靠边缘向内最大占用 `8 + 34 + 6 + 260 = 308 DIP`。
- 宿主需要按元素身份，在锚点与展开体之间做跨 Blob 的过渡。正文沿用簇内 SDF 并集遮罩。全幅背景仅覆盖所属展开体的内轮廓，独立于正文 Key，不跨呈现迁移。
