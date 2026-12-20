# 任务栏占位（实验性）

Island 默认测量底部任务栏的可用空隙，不需要 Windhawk。若希望窗口列表为停靠区让位，可在 Windows 11 x64 原生底部任务栏试用这个独立的 Windhawk 模块。它使用 Explorer 非公开的 XAML 布局；系统更新或其他修改按钮间距的模块可能使它失效。Windows 10 只使用空隙检测。

1. 在仓库根目录用 Python 3.10+ 运行 `python scripts/taskbar/build.py`。脚本下载固定版本的 [Taskbar Margin 1.1](https://github.com/ramensoftware/windhawk-mods/blob/1bd79d42195b1c91f64d749df0d0f12698905957/mods/taskbar-margin.wh.cpp)，核对 SHA-256，在 `target/island-taskbar.wh.cpp` 生成独立的 GPL-3.0 模块源码。此步骤不安装模块。
2. 在 Windhawk 中新建本地模块，用生成的完整源码替换模板，编译并启用。不要与其他改写 `TaskbarFrameRepeater` 边距的模块叠加。
3. 运行本次构建的 Island，右键或 `Alt` + 左键拖动整条停靠区到任务栏一侧，松手确认。模块只在相应屏幕上请求 `184 DIP`（按 Island 的缩放换算），内容变化不会反复调整系统按钮。拖出、关闭 Island 或禁用模块会释放占位。

模块只读名为 `NodeLane Island taskbar` 的不可见标记窗口的边界，通过窗口的创建、销毁跟踪请求。Explorer 重建时若窗口先于 XAML 就绪，最多重试 10 次、间隔 500 毫秒，正常停靠没有定时器。宿主根据 UI Automation 实测布局决定是否进入空隙；不足时仍在同侧工作区显示。

## 本机复核

```powershell
cargo test --locked -p island-core --test stage_input taskbar
cargo test --locked -p island-win --lib taskbar
$env:ISLAND_EXPORT_TASKBAR_FRAMES = "$PWD\target\taskbar-frames"
cargo test --locked -p island-win --lib real_taskbar_drag_and_hit_regions -- --ignored --nocapture
```

最后一项需要主屏任务栏两端各有至少 `184 DIP` 空隙，使用本机任务栏、窗口消息、GPU 回读和输入区域验证 Dock 与 Detached Blob 的拖入、换侧和拖出。模块本身需另在启用 Windhawk 的桌面验收：检查窗口列表排满时的溢出、开始按钮与托盘、左右切换、拖动取消、宿主异常退出和 Explorer 重启。
