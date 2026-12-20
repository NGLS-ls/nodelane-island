# 快捷命令

只要发布 [Activity](publication.md#activity)，用户就可以在「快捷键」或插件详情中为它设置「展开或收起」。**无需声明命令或注册回调**，已有插件同样适用。每个 Activity 独立设置，默认均不占键。

宿主按插件来源、插件 ID 和 Activity ID 识别目标。保持 ID 稳定，改文案、换布局、切换渠道或拖出 Dock 都不需要重新绑定。结束发布时释放系统注册，保留用户设置；再次发布同一目标时恢复。Alert 和 Transient 的单次发布不会生成入口。

## 自定义操作

只有要提供额外操作时才在 [Header](header.md) 添加 `==Commands==`。下面的计数器自动获得「展开或收起计数器」，另外提供「加一」和「清零并查看」。

`@api` 仍为 `1`。已发布的 `0.4.9` 及更早版本无法识别 `==Commands==`，发布带自定义操作的插件时请把 `@min_host` 设为支持快捷命令的宿主版本。

```lua
--[[
==IslandPlugin==
@id counter
@name 计数器
@version 1.0.0
@api 1
==/IslandPlugin==
==Commands==
increment = { label = "加一", description = "后台计数，不打断输入" }
reset = { label = "清零并查看" }
==/Commands==
]]
local act = island.activity {
  id = "main",
  state = { n = 0 },
  view = function(s)
    local value = island.ui.text(tostring(s.n))
    return {
      compact = { trailing = value },
      expanded = { center = island.ui.text("已计数 " .. s.n .. " 次") },
    }
  end,
}
island.commands {
  increment = function() act:set { n = act.state.n + 1 } end,
  reset = function(ctx)
    act:set { n = 0 }
    ctx:expand(act)
  end,
}
```

## 声明和注册

- 每个插件最多声明 64 项自定义操作。键是稳定的命令 ID，限 1–64 个 ASCII 字母、数字、`_` 或 `-`。`label` 必填，最多 80 个字符；`description` 可选，最多 256 个字符。两者均为非空单行文本。`kind` 可省略，只接受 `action`。
- ID 用操作含义命名，例如 `inspect_processes`。同一功能改显示名、切换呈现方式时保留 ID；更换功能含义时换 ID。按钮与快捷命令可调用同一个 Lua 函数。
- 在入口顶层用 `island.commands { ... }` 一次注册全部自定义操作。多余、缺少或重复注册会报错。宿主仅在初始化成功后启用命令。按键通过本代消息泵调用 `function(ctx)`，默认不改变焦点。
- `island.command_hotkey("increment")` 在调用时读取本插件的配置，返回如 `"Ctrl+Alt+K"` 的规范字符串，未设置或已停用时返回 `nil`，未声明的 ID 报错。实际注册冲突以偏好页为准。改绑不要求重新加载插件。

## 请求展开

`ctx:expand(act)` 只在当前 `action` 的同步回调内有效，最多请求一次。只能传入本插件仍在发布的 Activity 句柄。回调报错、返回前目标被替换或结束时取消请求。不能把 `ctx` 存到计时器、HTTP 回调或其他事件中继续使用。

宿主在快照到达后复核触发顺序、前台窗口和插件代次。后续快捷键、岛内点击或滚轮、宿主收到的岛外按下都会取消尚未兑现的展开请求。已展开时不会反向收起。隐藏、关闭渠道和强提醒优先。按需或折叠在「更多」中的活动可以直接唤出，已拖出的活动在原处展开。

自动入口和 `ctx:expand` 与单击使用相同的焦点规则：不进入键盘导航，只有设置了 `autofocus` 的[正文编辑框](views/content.md#正文编辑框)会自动借焦点。再按活动快捷键、点击岛外或将鼠标移入再移出可收起。

命令接口不提供键盘原始事件、改绑、调用其他插件或任意展开入口。停用或卸载插件会释放注册；同一来源恢复时可沿用配置。更换签名、开发入口路径、操作 ID 或 Activity ID 后，原绑定留在「需处理」供清理。

[API 目录](index.md) · [加载与事件](runtime.md)
