# NodeLane Island

应用正式名称为 **NodeLane Island**。它在 Windows 桌面边缘或底部任务栏显示一块会变形的黑色胶囊，承载由**插件**提供的实时信息。本文件只定义术语，不含实现细节。

## 岛与呈现

**Island（岛）**:
宿主呈现的可变形黑色整体。**Dock** 默认跟随光标所在显示器，**Detached Blob** 留在各自的停放屏幕，**Transient** 可在指针所在显示器就近出现。
_Avoid_: 刘海、Notch、窗口、浮窗、岛体

**Blob**:
**Island** 中一个独立的连通纯黑形状；两个 Blob 靠近时以**液桥**液态耦合，松手融合后合并为**同一条连续胶囊 Blob**，拖出时再从胶囊中液态撕裂分离。
_Avoid_: 气泡、子岛、主岛、小圆

**单元（Segment）**:
多 **Activity** 无缝融合在同一条胶囊 **Blob**（**Dock** 或 **Detached Blob**）内部时，每个 Activity 所占据的独立交互槽；沿胶囊主轴排列，平时单元间纯黑留白、不画分割线，悬停时浮现同心浅底，可单独单击附着展开或左键拖出撕裂。
_Avoid_: 分区、格子、Tab、子胶囊

**液桥**:
两个 **Blob** 之间由 `smooth-min` 耦合形成的连接部分；拖动时可拉伸、可断开，**锚点**与**展开体**之间为常驻液桥。
_Avoid_: 颈部、连接线、桥接

**簇**:
在同一绘制表面内合成的一组 **Blob**。展开体与其**锚点**同簇；拖动或恢复飞行中与目标 Blob（**Dock** 或任意 **Detached Blob**）保持**液桥**连接的 Blob 临时并入目标簇。
_Avoid_: 分组、图层

**Dock（停靠区）**:
吸附在目标显示器工作区四边之一或底部任务栏空隙内的胶囊 **Blob**，默认上中。上下边和任务栏内横排，左右边竖排，以单条连续胶囊承载所有未脱离的可见 **Activity** **单元**。
_Avoid_: 主岛、刘海、底座

**Detached Blob（脱离 Blob）**:
用户把一个或多个 **Activity** 拖离 **Dock** 后停放在工作区或底部任务栏空隙内的独立胶囊 **Blob**。可与 Dock 或另一 Detached Blob 无缝合体。
_Avoid_: 浮窗、悬浮球、小部件、子岛

**Placement（停放位置）**:
用户为某个 **Detached Blob** 选定并由宿主持久化的显示器、工作区位置与吸附边或任务栏侧别，以及内部有序 **Activity** 列表；插件不可读取或设置。
_Avoid_: 坐标、布局、窗口位置

**Presentation（呈现）**:
**Activity** 在 **Island** 上的显示形态，包括 Compact、Minimal 和 Expanded。**Alert** 与 **Transient** 使用 Compact 或 Expanded。
_Avoid_: 模式、布局、尺寸

**Compact**:
胶囊 **Blob** 中的完整呈现，横排使用 leading 与 trailing 两个 **Slot**，侧边 Activity 可使用单个 vertical Slot。**更多**让每项单独占一行。`peek` 级 **Alert** 可作为临时单元滑入，**Transient** 使用单个紧凑单元。

**Minimal**:
同一胶囊 **Blob** 超过精简触发长度时，低 **Priority** 单元逐个收窄成的 `22 × 22` 精简呈现。侧边没有竖排设计时也使用它，缺失时以插件图标代替。悬停时横排原地舒展，竖排向内侧显示横向 Compact。

**Expanded**:
**Activity** 默认点按展开，可开启「鼠标停留时展开」。**Transient** 由用户点按展开，**Alert** 按打扰等级展开。**展开体**提供 leading、trailing、center、bottom 四个 **Slot**。Activity 和 Transient 可选 S / M / L / XL，banner 可选 S / M / L，prominent 固定使用 XL。

**全幅背景**
铺满**展开体**内轮廓的一层或多层装饰画布或图像。它位于四个 **Slot** 的下方，不占布局空间，不接收输入。

**滚动正文**
在 **Activity** 或 **Transient** 的 bottom **Slot** 内由用户纵向滚动的只读纯文本。宿主按文档 **Key** 记录本次展开期间的阅读位置。

**正文编辑框**
在 **Activity** 的 bottom **Slot** 内由用户激活的单行或多行纯文本控件。宿主管理草稿、选区和焦点，按插件订阅回传编辑事件。

**锚点（Anchor）**:
展开时与**展开体**以常驻**液桥**相连的胶囊 **Blob**（被单击单元所在的 Blob，或 Alert 所附着的 Dock）；仅含单单元且元素全部迁走时并入展开体，含多单元时其余单元保留在锚点内、锚点不并入。工作区上下空间均不足时 Detached 锚点可临时下移。
_Avoid_: 标题栏、头部、把手

**展开体（Expanded Blob）**:
承载 **Expanded** 的 **Blob**，全局同一时刻最多一个。展开体从**锚点**内部生成，贴边和任务栏内的胶囊朝工作区内侧展开，自由停放的 Detached Blob 优先向下、放不下时向上展开。**Transient** 从胶囊原位展开。
_Avoid_: 面板、弹窗、卡片、抽屉

**迁移（Migration）**:
同一 **Activity** 或 **Transient** 中，元素在胶囊与**展开体**之间连续移动的 **Transition**。同一元素在屏幕上只出现一次。
_Avoid_: 复制、飞入、Hero

**Idle（空闲态）**:
**Dock** 无可见单元时的待命胶囊。开启自动隐藏后，Idle 和有单元的 Dock 都能缩成小黑条。

**Hidden（隐藏态）**:
前台应用触发全屏隐藏或用户手动暂停时，**Island** 完全不可见且不可交互的状态。仅全屏隐藏允许用户开启 `break_fullscreen` 的 prominent **Alert** 及其 Dock **锚点**穿透。自动隐藏或窗口最大化时可唤出的小黑条不属于 Hidden。

**Slot**:
一种 **Presentation** 中由宿主划定的内容区域，插件可在其中自由编排 **View**。
_Avoid_: 区域、槽位、面板

## 活动

**Activity（活动）**:
插件发布到 **Island** 上的一条持续存在的信息单元（如正在播放、计时器），归属一个 **Channel**，拥有状态和每种 **Presentation** 的 **View**。
_Avoid_: 卡片、通知、Widget、Live Activity

**Alert**:
插件发布的一次性提示（如电量不足、耳机已连接），按所属 **Channel** 的**打扰等级**显示，到期、被处理或被压制后结束。
_Avoid_: Toast、弹窗、通知

**更多**
单击 **Dock** 的三点后纵向排列隐藏的 **Activity**，每行显示真实的 **Compact**，各行用**液桥**相连。

**Transient（临时岛）**
插件响应用户操作在指针附近发布的临时胶囊。宿主确定位置，用户点按后原地展开。它使用 **Activity Channel**，不占 **Dock** 单元，也不参与融合或停放。

**Channel（渠道）**:
插件在 **Header** 中静态声明的一类 **Activity** 或 **Alert**；用户按 Channel 配置常驻程度（always / on_demand / off）与打扰等级。
_Avoid_: 分类、主题、权限

**打扰等级（Interruption Level）**:
**Alert Channel** 的属性，取 peek（临时借用 Compact）、banner（附着展开 S/M/L）、prominent（附着展开 XL、等待处理）之一；插件声明默认值，用户可覆盖。
_Avoid_: 优先级、重要性

**Priority（优先级）**:
**Arbiter** 决定同一胶囊 **Blob** 内各 **Activity** 排列优先级及超宽时谁先收窄为 **Minimal** 单元的数值，插件给默认值，用户可覆盖。

**Arbiter（仲裁器）**:
根据 **Channel** 用户策略、**Priority**、打扰等级、时间先后与脱离分组状态，决定 **Activity**、**Alert** 和 **Transient** 的显示与抢占顺序。
_Avoid_: 调度器、管理器

## 视图

**View**:
插件声明的、不可变的内容描述树（文本、图像、进度、栈等），由宿主负责布局与动画。
_Avoid_: 组件、控件、Widget、DOM

**Key**:
作者指定的 **View** 节点稳定身份，用于差分、跨 **Presentation** 迁移和动作路由。

**时钟快照（Clock）**:
插件给定位置和倍率、宿主记录单调时间基准的不可变值。暂停、跳转或变速时由插件替换。

**进度绑定（Progress Binding）**:
将**时钟快照**的一个区间映射到 `0..1` 的不可变描述。宿主在绘制时统一采样，可供多个 **View** 复用。

**Transition（过渡）**:
宿主在两棵 **View** 之间、或两种 **Presentation** 之间自动执行的动画。文字支持 `numeric`（数字滚动）和 `fade`（单层淡入）。文字、采样图和画布可用 `none` 直接替换内容。插件不能逐帧驱动。

## 插件

**Plugin（插件）**:
以单个 `.lua` 文件或含 `init.lua` 的文件夹开发，通过插件包安装的受信任程序，可发布 **Activity**、**Alert** 和 **Transient**。
_Avoid_: Mod、扩展、脚本、Widget

**Header（头部）**:
插件源码顶部的元数据注释块（id、名称、版本、默认 **Settings**、**Channel** 和**快捷命令**声明），无需执行插件即可读取。

**快捷命令（Command）**:
用户可为其分配全局快捷键的功能。宿主为已发布的 **Activity** 自动提供展开或收起入口。插件仅在 **Header** 中声明自定义操作。绑定随功能保留，与具体呈现无关。

**Settings（设置）**:
插件在 **Header** 中显式声明类型、约束与默认值、用户在 `config.toml` 或 **NodeLane Island 插件与偏好** 中覆盖的非敏感配置项（敏感凭据归入宿主本机凭据库）。

**Native Module（原生模块）**:
插件随附的预编译 DLL，经 LuaJIT FFI 或 Lua C 模块机制加载。
_Avoid_: 原生插件、C 插件

**内核（Kernel）**:
宿主中只提供与具体业务无关机制的部分（外形与动画、布局、**Arbiter**、插件运行时、输入路由），对插件暴露内核 API。
_Avoid_: 核心服务、引擎

**插件源（Plugin Source）**:
提供插件发行信息和下载的 NuGet V3 源。官方源是可编辑的缺省源，所有源的插件遵循同一套安装和更新规则。

**Safe Mode（安全模式）**:
宿主在检测到某个 **Plugin** 导致上次异常退出后，自动停用该插件的状态。
