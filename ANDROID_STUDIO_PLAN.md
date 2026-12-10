# Andcode Android 工作区实施计划

以用户提供的 OnlineFM / TECNO KH6 的 macOS Android Studio 浅色窗口截图为视觉基准。首版面向本地 Gradle 工程和 USB 真机。第一份可日用版本的验收路径是：打开 FM 工程 → 选择 `:app` 的 `psDebug` → 选择 TECNO → Run → 在 Logcat 查看当前应用的日志。

本计划基于 Andcode `main` 的 `9c4be0217f`。下方复选框表示交付进度，源码接入点描述此基线已有的能力。

## 1. 窗口布局与交互

| 区域 | 入口与内容 | 交互约定 |
| --- | --- | --- |
| 顶部标题栏 | 左侧为 macOS 窗口按钮、项目名、Git 分支。靠右依次为设备状态与选择器、运行配置（如 `app`）、Run / Stop、Gradle Sync | 设备先于运行配置。无设备时仍能 Sync。构建中显示进度和取消入口，构建失败可打开完整输出 |
| 左上工具栏 | Project、Commit、Build Variants | 三个入口打开左 Dock 对应面板。Project 用真实文件树；Commit 复用变更列表、暂存与提交；Build Variants 按模块列出当前选择 |
| 左下工具栏 | Logcat、Git、Terminal | Logcat 和 Terminal 展开底部 Dock，保留左侧项目树。Git 首版打开已有 Git Graph 历史标签页，与 Commit 的工作区变更视图区分 |
| 中央编辑区 | 文件标签、代码编辑器 | 文件标签仅占中央栏。开关左右面板时保留当前文件、光标和编辑分栏 |
| 右侧工具栏 | Running Devices、Device Explorer | 点击后在右 Dock 切换。Device Explorer 从上到下为面板标题、设备选择器、Files / Processes、操作栏、文件表格；首版实现 Files，Processes 后续接入 |
| 底部面板 | Logcat 标题、设备选择器、过滤框、日志列表 | 横跨左栏、编辑器和右栏，左右工具栏贯穿到面板两侧。支持截图中的组合查询 `package:com.funbase.xradio tag:http` |
| 底部状态栏 | 文件路径、Gradle 构建状态和进度、编辑器状态 | 收起 Logcat 后仍能看到构建进度；点击可查看构建输出 |

**初始尺寸。** 截图中 Commit、编辑区、Device Explorer 的宽度约占上半区的 21%、45%、34%，Logcat 高度约占可用内容区的 45%。这些比例用于首次展开时的视觉对齐；随后按工作区恢复用户拖动后的尺寸。采用截图的浅灰窗口背景、浅色内容区、窄间隔、圆角和选中态，颜色复用 Zed 主题变量。

**布局验收。** 同时打开 Commit、Device Explorer 和 Logcat，三个入口都能反映各自的打开状态。收起 Logcat 时上方三栏一起增高，再次打开时恢复原高度。把焦点切回编辑器后，三个面板仍保持展开。

## 2. Zed 源码接入点

| 接入点 | 已有能力 | 计划改动 |
| --- | --- | --- |
| [workspace.rs](crates/workspace/src/workspace.rs)、[dock.rs](crates/workspace/src/dock.rs) | Workspace 创建左、右、底三个 Dock，并将三组 PanelButtons 放入状态栏。已有 `BottomDockLayout::Full` 横跨三栏 | 在 Android 工作区布局中使用 Full，将工具入口放到两侧竖栏。按钮位置与内容展开位置独立，沿用 Dock 的激活、焦点和尺寸管理 |
| [title_bar.rs](crates/title_bar/src/title_bar.rs) | 已有项目名、分支及平台标题栏 | 增加 Android 运行控件插入位置；保留系统窗口按钮和可拖动区域 |
| [zed.rs](crates/zed/src/zed.rs) | 集中加载 ProjectPanel、GitPanel、TerminalPanel | 在同一装配层注册 Android 运行控件和面板，避免通用 workspace 依赖 Android 工具 |
| [project_panel.rs](crates/project_panel/src/project_panel.rs)、[git_panel.rs](crates/git_ui/src/git_panel.rs)、[terminal_panel.rs](crates/terminal_view/src/terminal_panel.rs) | 项目树、提交、终端会话均已有实现 | 新入口分发给已有动作，切换面板时复用同一个实例 |
| [git_graph.rs](crates/git_ui/src/git_graph.rs) | Git Graph 是编辑区 Item，有 `git_graph::Open` 动作 | 左下 Git 按钮直接调用该动作。需要底部历史视图时再评估 Dock 适配 |

建议增加一个 `crates/android_tools`，在其中组织设备监听、Gradle 同步、运行会话和 Android 面板；主程序负责装配。Android 工程使用新布局，普通工程沿用已有布局。识别时以 Gradle 根及 Android 插件为依据，同时提供手动启用入口，覆盖多模块和通过 convention plugin 应用 Android 插件的工程。

## 3. 工程、设备和运行状态

| 状态 | 所属范围 | 使用规则 |
| --- | --- | --- |
| ADB 设备列表 | 应用级 | 一份监听维护序列号、机型与在线、离线、未授权状态。展示机型名，命令使用序列号定位设备 |
| Gradle 工程模型 | 每个 Gradle 根 | 保存模块路径、模块类型、已启用的 variant 和运行所需元数据。只有成功同步后才替换上一次结果 |
| 当前运行选择 | 每个工作区 | 保存目标设备、运行模块和各模块 variant。顶部、Logcat、Running Devices、Device Explorer 共用同一选择；已选设备断开时显示断开状态 |
| 正在执行的 Run | 每次启动 | 固定本次工程、模块、variant、设备序列号。执行期间切换界面选择只影响下一次启动；Stop 指向原会话与应用 |

### Gradle Sync 与 Build Variants

1. 使用工程自己的 Gradle Wrapper、指定的 JDK 及项目运行参数。允许附加本地 `-I` 脚本；Sync 与 Run 共用配置，覆盖 FM 项目的 GP / PS 构建方式。
2. 先在 FM 工程验证随 Andcode 提供的 init script 能通过该工程版本的 Android Gradle Plugin（AGP）Variant API 导出应用模块、库模块与已启用的 variant。读取实际模型，支持多个 flavor dimension 和被禁用的组合。部署所用的 APK 清单在构建成功后按产物元数据获取。
3. 顶部运行配置列出可运行的应用模块，Build Variants 面板维护模块的 variant 选择。首版 Sync 的交付范围是构建与部署模型；Android 语义索引、按 variant 更新代码补全属于独立能力。
4. 同步失败时展示失败阶段与 Gradle 输出，旧模型标记为过期。项目配置发生变化后，用户可以重新同步。

### Run、Stop 与 Logcat

1. Run 依次完成构建、安装、启动。按所选 variant 的产物读取最终 application ID，处理目标设备所需的 APK 集合，在该设备解析 Launcher Activity。向窗口持续报告当前阶段与错误。
2. 构建中点取消应终止本次构建流程；已运行时点 Stop 应停止本次启动的设备上的目标应用。设备中途断开时结束对应操作并显示原因。
3. Logcat 以所选设备为数据源，支持应用包、Tag、级别、文本组合过滤，以及暂停、继续、清空当前视图。用有上限的缓冲区和批量 UI 刷新承载连续日志；按包过滤时处理应用重启后的 PID 变化。切换设备时关闭旧日志流并标明新来源。

### Device Explorer 与 Running Devices

- **Device Explorer** 首版提供 Files 树、按需展开、刷新、导出，表格显示名称、权限、日期和大小。对可调试应用使用 `run-as` 读取私有目录；权限受限时在对应节点展示原因。后续补 Processes 标签的进程列表。
- **Running Devices** 首版在右侧展示设备并按选定序列号启动 scrcpy。内嵌投屏单独验证解码、GPUI 渲染、输入坐标变换、旋转和断连回收；内嵌完成后再按展开态截图精调。

## 4. 实施顺序与交付标准

| 进度 | 阶段 | 可验收的结果 |
| --- | --- | --- |
| [x] | M1 · 工作区布局 | 按截图放置左右竖栏、顶部控件和跨三栏底部 Dock。接通 Project、Commit、Git、Terminal。待接入能力显示禁用态；用布局预览验证 Commit、Device Explorer、Logcat 同时展开及尺寸恢复 |
| [ ] | M2 · 真机运行首版 | 接通设备选择、Gradle Sync、Build Variants、Run / Stop、Logcat。用 FM 工程切换 `gpDebug` 和 `psDebug`，检查构建、安装、启动和日志都对应所选 variant；测试无设备 Sync、未授权、断连、取消和应用重启 |
| [ ] | M3 · 设备工具 | 能从选中测试机浏览并导出可读文件，从右侧启动该设备的投屏。连接两台设备时，切换选择后文件和投屏指向正确目标 |
| [ ] | M4 · 深度集成 | 右侧内嵌投屏可触控，旋转后坐标正确 |

第一个 PR 对应 M1，第一份日用版本对应 M2。M1 用截图和交互验收；M2 起使用真实 Gradle 工程和设备验收。每个阶段完成后，在对应行勾选并记录实际验证的工程、设备或测试结果。

### M1 实现与验收记录

- 外观基准为 macOS Android Studio 2026.2.3 的 Islands Light，编辑器配色为 Light。内置 `Studio Light` 使用 Inter 界面字体、JetBrains Mono 编辑器字体和浅灰窗口底色。工具栏采用 IntelliJ Platform 和 Android Studio 的 SVG，Run / Stop 保留彩色图层。
- macOS 默认从 `~/.config/zedroid` 读取用户配置，首次启动使用 Studio Light；深色预置为 Studio Dark。使用 `--user-data-dir` 启动时，仍从指定目录的 `config` 子目录读取配置。
- 本地工作区先检查 Gradle settings 文件，再检查根构建脚本、`app` 构建脚本、默认版本目录或 settings 中的 Android 插件声明。自定义 convention plugin 项目可在命令面板执行 `android: toggle workspace layout`。手动切换作用于本次工作区会话。
- 左上 Project / Commit 切换同一个左 Dock。左下 Git 打开 Git Graph，Terminal 打开底部终端。点击 Logcat 或 Device Explorer 可以开合对应面板。顶部设备菜单可刷新 ADB 列表并选择目标，运行配置菜单与 Build Variants 共用 Gradle 返回的应用变体。Logcat 已接入 ADB 真机日志，支持组合筛选、暂停、清空、分屏和多标签。Device Explorer 文件列表仍为布局预览。
- macOS 原生预览命令为 `cargo run --locked -p zed --bin zed-visual-test-runner --features visual-tests -- --android-layout`。它使用临时 Gradle / Git 工程，同时展开 Commit、Device Explorer 和 Logcat，再调整 Logcat 高度、切回编辑器、收起并重新展开 Logcat。三个状态的截图写入 `target/visual_tests/android-layout-*.png`。
- 已用 OnlineFM 的 `gradle/libs.versions.toml`、直接声明插件的 Gradle 脚本及普通 Gradle 反例独立验证插件匹配逻辑。
