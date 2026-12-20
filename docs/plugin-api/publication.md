# 发布与预览

持续状态用 Activity，一次提醒用 Alert。在指针旁响应用户操作用 [Transient](#transient)。以下示例使用[配额插件的 Header](header.md)，用这段代码替换它的 Lua 正文。

## Activity

在 Header 中声明 `@min_host 0.4.2`。将「剩余配额」渠道设为按需，下面的示例会在配额降至预警阈值时自动出现在 Dock。

```lua
local ui = island.ui
local function view(s)
  local value = ui.text(s.pct .. "%", { key = "pct", transition = "numeric" })
  local icon = ui.symbol("Download", { key = "icon" })
  return {
    active = s.pct <= island.settings.low,
    compact = { leading = icon, trailing = value },
    minimal = icon,
    expanded = { size = "s", leading = icon, center = ui.text("配额"), trailing = value },
  }
end
local act = island.activity {
  id = "main", channel = "level", priority = 50,
  state = { pct = 80 }, view = view,
}
act:set { pct = 19 }
```

- `id` 在插件内唯一，默认 `main`，不能使用保留前缀 `\0island/transient/`（`\0` 是 NUL）。`channel` 默认 `default`。`priority` 默认为 50，限制到 0–100，用户可覆盖。超过精简触发长度时，宿主优先将低优先级 Activity 收窄为 Minimal。未提供 `minimal` 时跳过密度精简，空间不足时仍可折叠。
- 宿主自动提供「展开或收起」[快捷命令](commands.md)。同一活动保持稳定的 `id`，以便结束再发布、换布局或重载后沿用用户绑定。
- [侧边竖排](views/index.md#侧边竖排)使用 `compact.vertical`，无可见内容时依次回退到 `minimal` 和插件图标。鼠标在精简单元上停稳后向内显示横向 Compact，报告 `compact`；开启「鼠标停留时展开」后直接进入 Expanded。插件仍只处理三种呈现。
- 三种发布均可用 `accent` 指定强调色，如 `"#0A84FF"`。
- 读 `act.state` 获取当前状态。`act:set(patch)` 浅合并后重新求值 `view`；`act:finish()` 结束 Activity。
- 在内容或活跃状态变化时更新。`view` 在插件线程根据状态构建[不可变快照](views/index.md)，不做阻塞操作。
- `active` 是 Activity 的 `view(state)` 返回表中的可选布尔值，每次省略均为 `false`。宿主不读取 `state` 中的同名字段。类型错误时更新失败，保留原状态、快照和动作。
- `on_demand` 下，`active = true` 自动参与 Dock 排序，不会自动展开，也不随临时单元归还。转为 `false` 后恢复按需唤出；若用户正展开该项，先保留为临时单元，按[原规则归还](../design/visual-and-motion.md#31-dock-按需唤出与更多)。`always`、`off`、Hidden 和已脱离的位置仍优先。
- `island.on("presentation", function(id, p) ... end)` 在呈现改变时收到 `compact`、`minimal`、`expanded` 或 `nil`（不可见）。[更多](../design/visual-and-motion.md#31-dock-按需唤出与更多)中正在显示的行也会收到 `compact`。热重载接管时新代会收到当前呈现。

## Alert

```lua
local function warning(pct)
  local text = island.ui.text("配额不足 " .. pct .. "%")
  return { compact = { leading = text }, expanded = { size = "s", center = text } }
end
local a = island.alert { id = "low", channel = "low", view = warning(20) }
a:update { view = warning(10) }
```

`view` 可传表或返回表的函数。发布、更新和预览都必须同时提供有内容的 Compact 和 Expanded，用户可以更改打扰等级。空字符串、空容器、空白占位和无绘制指令的画布不算内容。[全幅背景](views/canvas.md#全幅背景)仅作装饰，不计入内容。

`id` 默认自动生成。同 ID 原地更新。`a:update` 只改提供的字段，其中 `view` 整份替换。更新失败保留原快照；按钮与 `on_end` 以最新有效快照为准。`a:dismiss()` 主动撤回。

`@min_host 0.4.2` 起，可在 `island.alert` 顶层传 `on_click = function() ... end`。点击整条提醒，或聚焦提醒本体后按 Enter / 空格，会执行一次主操作，随后回传 `on_end("user")`。点击子控件、点外部、按 Esc 或超时不会执行主操作。无需另放按钮。见[原通知点击](notifications.md#点击原通知min_host-042)。

### 打扰等级

`channel` 默认 `alert`，单次调用不能改等级。`duration` 指定 banner 或 prominent 的停留秒数，`ttl` 指定 banner 的排队期限（秒）。

| 等级 | 显示与计时 |
| --- | --- |
| `peek` | Compact，固定 1.5 秒。已有展开体时抑制。同渠道的新提示替换旧提示，其他渠道排队 |
| `banner` | Expanded，默认停留 3 秒，悬停暂停，移出后至少保留 450 ms。`ttl` 默认 10 秒，从首次入队起算 |
| `prominent` | 强制 Expanded-XL，最长 30 秒。抢占用户展开和 banner，后者带剩余时长回队。用户可开启 `break_fullscreen` |

同渠道、同等级更新仅重置正在显示的 `peek` 的停留时间。点击岛外或操作其他窗口不关闭提醒，也不触发 `on_end("user")`。

`on_end(reason)` 接收 `timeout`（停留到期）、`user`（用户处理）、`preempted`（同渠道其他 peek 替换）、`suppressed`（渠道关闭、隐藏或无法显示 peek）或 `expired`（排队过期）。主动撤回和卸载不回传。

## Transient

在 Header 的 `==IslandPlugin==` 中声明 `@min_host 0.2.0`。同时使用全幅背景或滚动正文时改为 `@min_host 0.3.0`。用户触发操作时调用 `island.transient`，宿主将胶囊固定在当时的指针附近，按所在屏幕的工作区避边。移动指针时胶囊留在原处，Dock 保持原位。

```lua
local function detail(text)
  return {
    compact = { leading = ui.text("查配额") },
    expanded = { size = "s", center = ui.text(text) },
  }
end
local t
t = island.transient {
  channel = "level",
  view = detail("正在读取…"),
  on_expand = function()
    t:update { view = detail("剩余配额 " .. act.state.pct .. "%") }
  end,
}
```

- `channel` 使用 Activity 渠道，默认 `default`。`always` 和 `on_demand` 都允许显示，`off` 抑制。全屏等[打扰限制](../design/visual-and-motion.md#32-临时岛)仍生效。预览按 Activity 返回视图。临时岛不进入 Dock 或 Placement，也不触发 `presentation`。
- `view` 是同时含有 Compact 和 Expanded 内容的表。整个 Compact 用于展开，不能绑定动作。Expanded 沿用 Activity 的档位、控件和[全幅背景](views/canvas.md#全幅背景)。[分页](views/navigation.md)和[滚动正文](views/content.md#滚动正文)只能选一种。
- 用户点按胶囊时，宿主向插件投递一次展开事件。在可选的 `on_expand()` 中启动异步请求。关闭事件会取消尚未处理的展开，并优先于积压的按钮和异步结果送达。已启动的请求仍需核对发布和请求身份。
- 用 `t:update { view = ... }` 整份替换视图，校验失败保留原快照。渠道、强调色、展开和结束回调在首发时指定。每次发布使用独立的局部句柄，关闭后的更新无效。
- 点外部、按 Esc、切换前台窗口或被抢占、抑制时，宿主调用一次可选的 `on_end()`，可在其中取消请求、释放敏感数据。`t:dismiss()`、同插件再次发布替换和卸载均不触发它，这些路径需自行取消请求。

## 预览

在入口顶层用 `island.preview(fn)` 注册，或把 `fn` 交给 `island.preferences` 的 `preview` 字段。下面复用前两个示例的构建函数：

```lua
island.preview(function(request)
  if request.kind == "activity" and request.channel == "level" then
    return { view = view(act.state) }
  elseif request.kind == "alert" and request.channel == "low" then
    return { view = warning(island.settings.low) }
  end
end)
```

- 请求含 `kind`、`channel`，Alert 另含 `level`。返回 `{view = ..., accent = ...}`，`accent` 可省略；未实现返回 `nil`。
- 从入队起限时 **300 ms**。预览可能早于偏好页挂载。只用当前状态或示例数据，不发请求、不执行动作。
- 切换 Activity 呈现复用快照。切换打扰等级会保存并应用渠道策略、更新预览，不会自动试发。点「试发」才重新请求 Alert 并提交仲裁。
- 未运行、未实现、超时和调用失败分别报告。普通错误只影响本次预览，不触发桌面 Alert，不记录异常原文或堆栈。原生异常停代后按未运行处理。

[API 目录](index.md) · [桌面 View](views/index.md)
