# NodeLane Island 插件 API

Windows 11 / Windows 10 22H2 x64 · LuaJIT 2.1（Lua 5.1 语义）· 内核 API 1 · 原生 ABI 2

插件声明内容和动作，用户选择显示策略，宿主负责布局和动效。

## 开始

- [写一个可运行的插件](header.md) — Header、Settings 和 Channel。
- [快捷命令](commands.md) — 自动切换 Activity 的入口、声明自定义操作、查询快捷键和请求展开。
- [加载与事件](runtime.md) — 开发目录、热重载、计时器、[时钟快照与进度绑定](views/progress.md#时钟快照与进度绑定)、诊断和恢复。
- [HTTP 请求](http.md) — 同步请求、异步回调和取消。
- [Windows 系统通知](notifications.md) — 订阅指定或所有应用、专属适配优先、替换与撤回。
- [发布与预览](publication.md) — [Activity 活跃状态与按需显示](publication.md#activity)、一次提醒和[指针旁的临时岛](publication.md#transient)。

## 组织界面

- [桌面 View](views/index.md) — Slot、布局、控件、[采样图](views/progress.md#采样图)、[滚动正文](views/content.md#滚动正文)、[正文编辑框](views/content.md#正文编辑框)和 `island.presentation`。
- [分页与短列表](views/navigation.md) — 用 `ui.pager` 的 [`initial_page`](views/navigation.md#首显页) 和 [`on_change`](views/navigation.md#翻页通知) 恢复上次浏览的页，或从 [Compact 图标直达指定页](views/navigation.md#从-compact-直达某一页)。
- [文字与图像](views/content.md) — [单行滚动](views/content.md#单行滚动)、[片段着色](views/content.md#片段着色)、[图像资源](views/content.md#图像资源)。
- [画布指令](views/canvas.md) — 静态图形、[悬停回调](views/canvas.md#悬停回调)、[循环滚动](views/canvas.md#循环滚动)与[全幅背景](views/canvas.md#全幅背景)。
- [插件偏好](preferences/index.md) — [从岛上打开设置](preferences/index.md#从岛上打开设置)、静态设置、`island.forms`、自定义页面和凭据。

## 原生模块与 SDK

- [FFI、Lua C 模块和原生线程](native.md) — DLL 装配、`island.h` 和事件投递。

宿主提供全局 `island`，通过 `require` 按需加载 [island.http](http.md)、[island.presentation](views/presentation.md) 和 [island.forms](preferences/forms.md)。业务模块由插件随包提供。表单子模块和自动生成的动作名是内部实现。

请使用与目标宿主构建对应的 SDK。LuaLS 从 `sdk/lua/island.d.lua` 读取全局声明，从 `sdk/lua/island/` 读取模块签名。原生接口以 `sdk/include/island.h` 为准。
