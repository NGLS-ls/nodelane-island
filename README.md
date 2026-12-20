<p align="center">
  <a href="https://island.nodelane.net/">
    <picture>
      <source media="(prefers-reduced-motion: no-preference)" srcset="docs/images/dock.webp">
      <img src="docs/images/banner.webp" width="880" alt="NodeLane Island — Windows 11 / 10 桌面灵动岛，音乐、倒计时和天气并排显示">
    </picture>
  </a>
</p>

<div align="center">
  <p>
    <a href="https://github.com/Wy2926/nodelane-island/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/Wy2926/nodelane-island?style=for-the-badge&amp;labelColor=1f2937&amp;color=3b82f6"></a>
    <a href="https://github.com/Wy2926/nodelane-island/releases"><img alt="GitHub Downloads" src="https://img.shields.io/github/downloads/Wy2926/nodelane-island/total?style=for-the-badge&amp;labelColor=1f2937&amp;color=16a34a"></a>
    <a href="#安装"><img alt="Windows 11 / 10 x64" src="https://img.shields.io/badge/Windows-11%20%2F%2010%20x64-0078d6?style=for-the-badge&amp;labelColor=1f2937"></a>
    <a href="#从源码构建"><img alt="Rust" src="https://img.shields.io/badge/Rust-c85222?style=for-the-badge&amp;logo=rust&amp;logoColor=white"></a>
    <a href="#插件开发"><img alt="LuaJIT 2.1" src="https://img.shields.io/badge/LuaJIT-2.1-3157be?style=for-the-badge&amp;labelColor=1f2937&amp;logo=lua&amp;logoColor=white"></a>
    <a href="docs/plugin-api/index.md"><img alt="Plugin API v1" src="https://img.shields.io/badge/Plugin%20API-v1-8b5cf6?style=for-the-badge&amp;labelColor=1f2937"></a>
  </p>

**NodeLane Island 是 Windows 桌面上的灵动岛，把音乐、计时和天气收进一条胶囊。**

点击展开，拖出单独停放，拖回就能融合。内容由插件提供，可在[插件商店](https://island.nodelane.net/#plugins)按需安装。

[**下载**](https://github.com/Wy2926/nodelane-island/releases/latest) | [官网](https://island.nodelane.net/) | [反馈](https://github.com/Wy2926/nodelane-island/issues) | [插件开发](#插件开发) | [插件仓库](https://github.com/Wy2926/nodelane-island-plugin) | [SDK](sdk)

</div>

> **想做自己的插件，但不会写 Lua？** 把[示例插件](https://github.com/Wy2926/nodelane-island-plugin/blob/main/sdk/examples/my-status.lua)和 [API 参考](docs/plugin-api/index.md)发给 AI 助手，试着说：「帮我写一个 NodeLane Island 插件，每隔 45 分钟提醒我起身走动，间隔可以在设置里修改。」[如何试运行插件 →](#插件开发)

> [!WARNING]
> 请仅从「[安装](#安装)」列出的官网或 GitHub Releases 下载并核对 SHA-256，勿使用第三方重新打包的版本。

## 界面预览

点歌名展开播放控制，点气温看逐时预报。装好「划词翻译」后，选中文字，点光标旁的「译」查看译文。

![插件界面：正在播放的媒体控制、天气的逐时预报、计时器的暂停与加时、划词翻译的原文和译文](docs/images/plugins.webp)

把计时器拖到手边，倒计时就能单独留在桌面上。想放回去时，拖近停靠区，看到两者相连后松手。[在官网试试拖动与融合 →](https://island.nodelane.net/#liquid)

## 安装

**系统要求：Windows 11 x64 或 Windows 10 22H2 x64（Build 19045）。** 两者共用同一个安装包。安装仅对当前用户生效，无需管理员权限。

1. 从[官网](https://island.nodelane.net/#get)或 [GitHub Releases](https://github.com/Wy2926/nodelane-island/releases/latest) 下载并运行 `Island-<版本>-windows-x64-setup.exe`。首次安装默认勾选「创建桌面快捷方式」，可取消。
2. 全新安装后首次启动会打开「插件 → 发现」。勾选想用的插件，点击「安装所选」。也可以跳过，稍后再装。
3. 点击系统托盘的黑白 **N** 打开「NodeLane Island 插件与偏好」。在左侧「插件」下点击已安装的插件，即可进入它的设置。

![插件与偏好中的「发现」页：选择正在播放、计时器和天气，点击右下角的「安装所选」](docs/images/discover.webp)

安装版和[免安装版（ZIP）](docs/distribution.md#免安装版zip)发现新版时会提醒一次。在「关于」点击「下载更新」，可查看进度、速度或取消下载。完成后选择「立即重启更新」，或选「退出时更新」等下次从托盘退出时更新。ZIP 版只更新原目录内的程序文件。详见[安装、升级与卸载](docs/distribution.md)。

## 快捷键

在「插件与偏好 → 快捷键」可为打开偏好、暂停或恢复显示、展开或收起任一活动以及[插件自定义操作](docs/plugin-api/commands.md)设置快捷键。已有插件自动支持活动快捷键，所有命令默认不占键。

按活动快捷键和单击一样展开，默认不抢焦点。再按一次或点击岛外即可收起。鼠标移入后再移出也会收起。

点击组合键或「未设置」开始录制，按 `Esc` 取消。「按键查找」可反查归属。岛内冲突可确认重新分配，其他应用占用时保留原键。点击行尾「…」可停用、启用或清除绑定。

## 调整停靠区

在「岛与环境」按分类调整停靠与外观、行为与动效、隐藏与捕获以及登录时启动。

- **停靠区位置**：默认顶部居中。上下边各有左、中、右三个预设，左右边各有一个居中预设。按住右键或 `Alt` + 左键拖动整条停靠区，松手吸附到最近的工作区边缘。点击示意图即可恢复预设。
- **避让关闭按钮**：默认开启。顶部收起的停靠区向右避让窗口和标签页的关闭按钮。右侧放不下时，从原位置下移，再向右找空位。原位可用后自动归位，手动拖动以新位置为准。贴在外部桌面顶栏时保持原位。
- **任务栏吸附**：左键把单个活动拖入底部任务栏的左半或右半，预览后松手即可独立停放；拖到已有胶囊上松手则合并。右键或 `Alt` + 左键可拖动整条胶囊。每屏每侧最多一条，停靠区优先。位置被占或空隙不足时暂退到同侧工作区，空出后自动回去。拖回桌面即可移出，`Esc` 取消。Windows 11 可试用[可选占位模块](scripts/taskbar/README.md)，让窗口列表为停靠区腾出宽度。
- **拖出与吸附**：左键拖动单个活动即可撕出。拖出的胶囊可以自由停放，也可以吸附四边或拖回其他胶囊合并。左右侧竖排，文字和图标保持正向，悬停精简单元向内显示横向读数，点击向内展开。
- **鼠标停留时展开**：默认点击展开。开启后，鼠标在停靠区或拖出的活动上停稳 0.3 秒即可展开，停在另一活动上 0.15 秒即可切换。单击始终立即生效。
- **自动隐藏停靠区**：默认关闭。开启后，鼠标移出 3 秒，停靠区缩成贴在工作区边缘或任务栏空隙底边的小黑条。在黑条上停稳 0.2 秒只恢复胶囊，收到提醒时也会自动显示。
- **全屏 / 最大化时隐藏**：全屏默认开启，隐藏整个岛。最大化默认关闭，开启后只有工作区内的停靠区会缩成小黑条，悬停即可恢复。任务栏内的停靠区照常显示，因空间不足退回工作区后，鼠标连续在外 3 秒才收起。两项各有白名单，点击对应行的「添加应用…」选择 `.exe`，按文件名匹配。白名单应用照常显示。例如，只把浏览器加入最大化白名单，最大化浏览网页时岛照常显示，全屏看视频时仍会隐藏。
- **截图中隐藏**：默认关闭。开启后，截图和屏幕录制中不显示岛。对应 `config.toml` 顶层的 `screenshot_hide = true`。无论开关是否开启，输入窗都会随交互区域收紧，减少截图工具误选整个工作区的情况。
- **精简触发长度**：例如设为「工作区的 30%」，横排按宽度、竖排按高度计算，超过阈值时低优先级的活动逐个精简。想让某个插件优先完整显示，可在「总览与停靠 → 停靠顺位」把它往前移。

![岛与环境的分类设置：停靠与外观、行为与动效及默认开启的避让关闭按钮](docs/images/preferences.webp)

点击停靠区的三点，在「[更多](docs/design/visual-and-motion.md#31-dock-按需唤出与更多)」逐行查看隐藏的活动。

## 安装与更新插件

- **商店安装**：在「[插件与偏好](docs/design/preferences.md) → 插件 → 发现」搜索插件，点击「安装」。点击「插件源」可[添加或管理来源](docs/design/updates-and-store.md#插件商店)。
- **本地安装**：在「已安装」中导入 `.island` 文件。安装版也可直接双击插件包，查看详情后确认安装。
- **更新插件**：正常启动时默认自动更新签名公钥相同、兼容且无冲突的插件，仍需处理的新版在岛上汇总提醒。运行中每 30 分钟静默检查，只刷新列表和侧栏角标。点击「插件」进入「发现」，点击提醒中的「查看更新」直达「可更新」，可逐项或批量更新，也可关闭启动时自动更新。

安装记录原子替换后，新版立即生效并热重载，已停用或被安全模式隔离的插件保持原状态。替换前出错，旧版继续运行；新版初始化失败则保留新版，可在「已安装」的插件详情中查看诊断并重载。

## 插件开发

NodeLane Island 内置 LuaJIT 2.1。一个 `.lua` 文件就能写插件，宿主负责布局和动效。在宿主仓库根目录运行以下命令，将插件仓库放在同级目录：

```powershell
git clone https://github.com/Wy2926/nodelane-island-plugin.git ..\island-plugins
```

按[运行第一个插件](https://github.com/Wy2926/nodelane-island-plugin/blob/main/docs/guide/index.md)启动「我的状态」，把「显示文字」从「就绪」改成「忙碌」，桌面和预览会一起更新。

教程假定宿主目录名为 `island`。如果使用默认克隆目录 `nodelane-island`，请将教程命令中的 `..\island` 换成 `..\nodelane-island`，并将插件仓库 `.luarc.json` 中的宿主 SDK 路径改为 `../nodelane-island/sdk/lua`。

- [开发指南](https://github.com/Wy2926/nodelane-island-plugin/blob/main/docs/index.md) · [可运行示例](https://github.com/Wy2926/nodelane-island-plugin/blob/main/docs/examples/index.md) · [随包模块](https://github.com/Wy2926/nodelane-island-plugin/blob/main/docs/modules/index.md) · [打包与发布](docs/design/plugin-publishing.md#打包与发布)
- [插件 API 参考](docs/plugin-api/index.md) · [HTTP 请求](docs/plugin-api/http.md) · [呈现模板](docs/plugin-api/views/presentation.md) · [偏好表单](docs/plugin-api/preferences/forms.md) · [Lua 声明](sdk/lua/island.d.lua) · [原生 ABI](sdk/include/island.h)

仅 Debug 或启用 `dev-tools` 的构建支持 `island --dev-plugins DIR`。指定[开发目录](docs/plugin-api/runtime.md#开发目录)后，保存源码即可热重载。正式版使用 `island-cli.exe` 打包后导入。

<details>
<summary>插件兼容性与 Windows 通知</summary>

插件沿用 `@api 1`。[临时岛](docs/plugin-api/publication.md#transient)和[画布循环滚动](docs/plugin-api/views/canvas.md#循环滚动)要求 `@min_host 0.2.0`。使用[全幅背景](docs/plugin-api/views/canvas.md#全幅背景)或[滚动正文](docs/plugin-api/views/content.md#滚动正文)时声明 `@min_host 0.3.0`。

插件可用 [`island.notifications.watch`](docs/plugin-api/notifications.md) 接收指定应用的 Windows 通知变化。自 `0.4.7` 起也可订阅所有应用，自动跳过已有专属适配或指定接收方的来源。在「插件 → 已安装」的插件设置中可切换接收范围。实验性监听不拦截系统横幅。

</details>

## 从源码构建

本仓库包含宿主、通用 SDK 和独立的 `island-cli.exe`，可以独立构建、测试和[分发](docs/distribution.md)。在 Windows 11 x64 上安装 Rustup、Visual Studio x64 C++ 工具与 Windows SDK，首次检出后在仓库根目录运行：

```powershell
git submodule update --init -- third_party/luajit
```

原地更换工具链时，先清理 `target/<profile>/build/island-luajit` 下的旧构建产物。

### 正式宿主

```powershell
cargo build --release --locked -p island -p island-preferences --bin island --bin island-preferences
```

`island.exe` 支持无参数启动、`--stats`（帧统计覆盖层）或传入一个本机 `.island` 文件的绝对路径。同目录放置 `lua51.dll` 和同一构建的 `island-preferences.exe`。后者仅在打开偏好时启动，关窗退出。

正式模式只按安装记录加载受管插件。发行包默认不带插件；发行方可通过 [`-Plugins`](docs/distribution.md#构建输入) 随附本地签名包，仅首次导入，卸载后不会自动装回。

## 本地开发与 CI

```powershell
cargo build --workspace --locked
cargo run --locked -p island -- --stats
cargo run --locked -p island -- --demo
```

在 `--demo` 中展开「便签」，点击[正文编辑框](docs/plugin-api/views/content.md#正文编辑框)即可输入。`Enter` 换行，「完成」或 `Ctrl+Enter` 提交并收起；正文只保留到本次演示结束。

提交前执行以下检查。核对 `island-core` 无依赖，`island-win` 与 `island-script` 互不依赖，宿主不依赖插件仓库。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo tree --locked --workspace -e normal --depth 1 --no-dedupe
```

默认测试在 Windows 桌面会话中直接启动 `island.exe`：`desktop` 检查真实绘制、Placement 恢复与静止零帧，`plugins` 用隔离的 AppData 检查插件加载、Presentation 回调、热重载和卸载。两项都无需另加 feature。另见 [GPUI 偏好窗口测试与截图](docs/qa-checklist.md#nodelane-island-插件与偏好)。

## Release 自检与测量

在 `--` 前加 `--features dev-tools`。测试偏好前先按正式构建命令生成配套进程。开发版与正式版默认写入同一个 `target/release/island.exe`，制作发行包前应重新运行正式构建命令。

```powershell
cargo run --release --locked -p island --features dev-tools -- --demo
cargo run --release --locked -p island --features dev-tools -- --self-test --idle-seconds 600
cargo run --release --locked -p island --features dev-tools -- --stats --dump-frames target/frames
cargo run --release --locked -p island --features dev-tools -- --cluster-spike
cargo run --release --locked -p island --features dev-tools -- --hit-test-spike
cargo test --release --locked -p island --features dev-tools --test desktop --test plugins
```

`--hit-test-spike` 需要可交互桌面，测量时保持鼠标静止。无 feature 的 Release 测试改为验证宿主拒绝开发参数；要在 Release 跑真实桌面和插件夹具，使用上面的测试命令。

## 开源协议

NodeLane Island 采用 [GNU 通用公共许可证第 3 版（GPL-3.0-only）](LICENSE) 发布。第三方组件和资源保留各自的许可，详见[第三方声明](docs/third-party.md)。
