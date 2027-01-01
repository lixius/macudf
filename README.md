<p align="center">
  <img src="assets/AppIcon_1024.png" width="128" height="128" alt="MacUDF App Icon" />
</p>

<h1 align="center">MacUDF</h1>

<p align="center">
  <b>让现代 macOS 上的外置移动光驱拥有 Windows 般的“U 盘模式”（UDF 2.01 + VAT 实时读写）</b>
</p>

<p align="center">
  纯原生 Rust 引擎（零第三方 Crate） + SwiftUI 菜单栏应用 · 无需关闭 SIP · 无需 KEXT
</p>

---

## 核心功能

- **真正的光盘“U 盘模式”（UDF 2.01 + VAT，已实测 Windows 10 双向读写互通）**
  - 支持空白 **CD-R / DVD-R** 从零格式化为符合 ECMA-167 / OSTA UDF 2.01 标准的 Live File System；
  - 像普通 U 盘一样在访达（Finder）中直接**拷贝读取、追加写入、新建目录、重命名与删除标记**；
  - 写入先在本地暂存合并，空闲自动或一键打包成单个 VAT 事务刻录到光盘，大幅节省一次写入光盘的链接扇区与元数据空间。
- **自动过滤 macOS 系统垃圾文件**
  - 在 VFS 内存层透明拦截 `.DS_Store`、`._*` AppleDouble、`.Spotlight-V100`、`.fseventsd`、`.Trashes`，绝不把系统垃圾刻死在光盘上。
- **双挂载引擎：零依赖开箱即用 + macFUSE 5 (FSKit) 增强**
  - **首选引擎**：动态 `dlopen` 加载 **macFUSE 5 (`backend=fskit`)**，原生用户态文件系统，无需关闭 SIP、无内核扩展（KEXT）；
  - **自动回退**：未安装或未启用 macFUSE 5 时，自动无缝切换为**内置纯 Rust NFSv3 环回服务**，装上就能直接读写；
  - **应用内一键安装 macFUSE 5**：未安装时可在菜单栏一键拉取官方最新版本（自动校验 SHA-256 与 Benjamin Fleischer 官方 Apple 开发者签名并注册 FSKit 扩展），也支持离线选择本地 `.dmg` / `.pkg` 安装包。
- **专业直观的状态监控与跨光驱加固**
  - 菜单栏实时展示 **Session 会话状态**（开放中 / 会话已关可追加 / 已封盘只读），并采用**多段彩色容量条**分别呈现「有效文件占用」「补齐/会话间隔与历史开销」「待刻录暂存」和「剩余可用空间」；
  - 插盘自动检测并挂载已格式化光盘；插入空白盘自动弹出快捷初始化卡片；格式化与刻录同步全程展示实时进度条；
  - 支持「快速弹出」（保持开放会话，继续追加）与「兼容弹出（关会话）」（写入标准 300 扇区补齐 + AVDP + 尾部 VAT，跨系统双向读写互通；空白轨道自动跳过避免重复损耗）；
  - 底层 SCSI MMC 驱动采用 `IMMED=1` 异步轮询、缓冲满长窗口重试、Write Parameters 兼容回退等跨厂商固件加固策略；支持原生「开机自启」（`SMAppService`）。
- **对标成熟产品的交互体验（v0.5）**
  - **读盘进度可见、可取消**：插盘后实时显示「macOS 正在检查 → 读取目录结构 → 挂载中」与计时，读取中可随时「取消读取」或直接 ⏏ 弹出；读不出的盘在卡片上直接给出结论与「重试 / 弹出」；
  - **刻录期间阻止 Mac 睡眠**：任何写盘命令（刻录、关会话、初始化、VAT 修复）都会自动持有系统电源断言，空闲 90 秒后释放，避免睡眠刻坏光盘；
  - **菜单栏即状态**：图标区分读取中 / 刻录中（带百分比）/ 待刻录数量 / 需处理 / 光驱断开；右键为系统标准快捷菜单；
  - **系统通知**：挂载完成、刻录完成或失败、可以安全取出、光驱断开时通知；
  - **面板内设置与日志**：设置页集中管理所有偏好（持久保存），日志页支持搜索、仅看问题、复制，完整日志写入 `~/Library/Logs/MacUDF/daemon.log`；
  - **一个「弹出」按钮**：关闭会话、仅卸载、强制卸载收进 ⌄ 菜单，不可逆操作二次确认；
  - **访达侧边栏**：可把 `~/MacUDF/Discs` 固定到访达侧边栏并使用光盘文件夹图标；首次启动有三步引导；
  - **快速接管（实验性）**：插盘后抢在 macOS 自身文件系统探测之前接管光驱，把难读光盘的等待从 1–3 分钟缩短到几秒。

---

## 系统要求

- **芯片**：Apple Silicon（M1 / M2 / M3 / M4，`arm64`）
- **系统**：macOS 15.0 (Sequoia) 及以上
  - 内置 NFSv3 引擎：macOS 15.0+ 零依赖直接可用；
  - macFUSE 5 FSKit 引擎：需要 macOS 15.4+（首次安装并注册扩展后需重启一次 Mac）。
- **硬件**：任意支持标准 SCSI MMC 命令集的 USB 外置光驱，主力适配 **CD-R / DVD-R**。

---

## 下载与安装（给普通用户）

1. 前往本仓库的 **[Releases](https://github.com/lixius/macudf/releases)** 页面下载最新的 `MacUDF-x.x.x-arm64.dmg`。
2. 双击打开 `.dmg`，将 **`MacUDF.app`** 拖入 **`Applications（应用程序）`** 文件夹。
3. **首次打开解除系统隔离提示**（因为个人开源软件未使用付费 Apple Developer 账号公证，直接双击可能会提示「已损坏」或「无法验证开发者」）：
   打开「终端（Terminal）」，执行下面这一行命令即可正常打开：
   ```bash
   xattr -cr /Applications/MacUDF.app
   ```
4. 在「应用程序」中双击打开 **MacUDF**，菜单栏右上角会出现光盘图标。

> **提示**：请务必将 `MacUDF.app` 放在 `/Applications` 目录中再勾选「开机自启」，否则移动应用路径后开机自启可能会失效。

---

## 使用指南

### 1. 插入全新空白 CD-R / DVD-R
- 插盘后点击顶栏光盘图标，界面会自动提示检测到空白盘；
- 输入想要的卷标名，点击 **「初始化 UDF 2.01」**（CD-R 约十几秒完成）；
- 初始化完成后会自动挂载并在访达打开目录（默认挂载在 `~/MacUDF/Discs/<卷标>`）。

### 2. 日常拖放与同步
- 直接往访达窗口里拖文件、改名或删除；
- 变更会先暂存（界面实时显示待刻录条目数与大小），默认空闲 **15 秒** 自动合并刻录一次，也可以随时点击 **「立即合并刻录同步」**，或改为 **「仅手动」**。

### 3. 「弹出」与「弹出并关闭会话」
面板里只有一个 **「弹出」**（⌘E），旁边的 ⌄ 菜单里还有「弹出并关闭会话」「仅卸载」「跳过同步强制卸载」。没有挂载的光盘（读不出、非 UDF、空白盘）也可以直接点光驱卡片上的 ⏏ 弹出。
- **弹出（日常推荐）**：把未刻录缓存同步到光盘并写入最新 VAT 后直接弹出，保持当前会话开放。后续插回可继续无缝追加，且在 Windows 10/11 上实测可直接读取；
- **弹出并关闭会话**：同步后会补齐 300 个扇区、写入会话级 AVDP 与尾部 VAT，并发送 MMC `CLOSE TRACK` + `CLOSE SESSION` 关闭当前会话。适合要拿到老式光驱、播放器或其他未装 MacUDF 的 Mac 上直接读取时使用（注：CD-R 每关闭一次多会话会消耗约 13~22 MB 物理引导区间隔，已写入文件不会重复占用空间）。

### 4. 设置、日志与快捷操作
- 面板底部 **「设置」（⌘,）**：开机自启、系统通知、挂载后打开访达、访达侧边栏、插盘自动挂载、默认挂载方式、默认自动刻录间隔、新盘卷标、快速接管（实验性）、macFUSE 状态与诊断信息；
- 面板底部 **「日志」（⌘L）**：搜索、仅看问题、复制；完整日志位于 `~/Library/Logs/MacUDF/daemon.log`；
- **右键菜单栏图标**：在访达中打开、立即同步、弹出、挂载 / 取消读取、设置、运行日志、退出；
- 面板快捷键：⌘R 刷新 · ⌘O 访达 · ⌘S 同步 · ⌘E 弹出 · ⌘M 挂载 · ⌘Q 退出。

> 插盘后 macOS 会先用自带的 `udf.util` 检查光盘，遇到尚未封盘的 CD-R/DVD-R 时可能要 1–3 分钟，面板会显示「macOS 正在检查光盘」与计时，完成后自动挂载。可在设置里开启「快速接管（实验性）」缩短等待。

### 5. 可选：启用 macFUSE 5 (FSKit)
- 如果机器尚未安装 macFUSE 5，菜单栏顶部会出现可选引导卡片，点击 **「一键安装 macFUSE 5」** 即可自动从官方仓库下载、校验 SHA-256 与官方开发者签名并弹出管理员授权安装；
- 若直连 GitHub 较慢，可点击 **「官网」** 手动下载官方 `.dmg` 后，点 **「本地安装包」** 完成校验与一键安装；
- 安装并自动注册扩展后，**重启一次 Mac** 即可切换为原生 FSKit 挂载（重启前内置 NFSv3 依然可正常使用）；
- macFUSE 的 FSKit 后端无法挂载到含空格或中文的路径，MacUDF 会自动把挂载目录名转换为 ASCII（如 `12 24 2026` → `12_24_2026`），访达中显示的卷名不变。

---

## 从源码编译

无需安装 Xcode，仅需 **macOS Command Line Tools**（Swift 6.0+）与 **Rust**（1.85+，Edition 2024）：

```bash
git clone https://github.com/lixius/macudf.git
cd macudf

# 运行全部单元测试与集成测试
cargo test --workspace
# 菜单栏 App 的单元测试（Swift Testing）
(cd app/MacUDFApp && swift test)

# 编译 Release 版本并安装到 /Applications/MacUDF.app
./scripts/build_app.sh

# 构建可分发的压缩 .dmg 安装镜像（输出在 dist/ 目录）
./scripts/build_dmg.sh
```

> 即使本机未安装 macFUSE 5 头文件，源码编译同样零依赖通过，且产出的二进制在运行时仍可通过 `dlopen` 自动支持 macFUSE 5。

---

## 命令行工具 (`macudf`)

`MacUDF.app/Contents/MacOS/macudf` 也是完整的命令行工具：

```bash
macudf probe                       # 探测已连接的 USB 光驱与光盘状态
macudf format --label MY_DISC      # 格式化空白 CD-R / DVD-R 为 UDF 2.01 + VAT
macudf info                        # 查看 UDF 卷信息、VAT LBA、NWA 与剩余容量
macudf ls /                        # 列出光盘目录
macudf put ./hello.txt /hello.txt  # 追加写入文件
macudf rm /hello.txt               # 写入删除标记
macudf mount                       # 前台挂载为可写目录（优先 macFUSE 5，自动回退 NFSv3）
```

---

## 项目架构

```text
macudf/
├── crates/
│   ├── macudf-mmc/     # 原生 macOS IOKit SCSI/MMC 驱动 + DiskArbitration 挂载拦截 + 模拟光驱
│   ├── macudf-udf/     # 纯 Rust ECMA-167 / OSTA UDF 2.01 Sequential + VAT 格式化与读写引擎
│   ├── macudf-vfs/     # 本地 CoW 暂存层 + 单次 VAT 事务合并 + macOS 垃圾文件过滤
│   ├── macudf-mount/   # macFUSE 5 (libfuse3 dlopen/FSKit) + 纯 Rust RFC 1813 NFSv3 环回服务
│   └── macudf-cli/     # CLI 工具与 Unix Socket 守护进程（插盘监听、空闲自动同步、刻录进度）
├── app/MacUDFApp/      # SwiftUI 菜单栏应用 + 应用内 macFUSE 5 官方签名校验安装器
├── assets/             # 应用图标（AppIcon_1024.png / AppIcon.icns）
└── scripts/            # build_app.sh（应用打包）与 build_dmg.sh（DMG 分发镜像打包）
```

---

## 注意事项与免责声明

- 本项目直接通过底层 SCSI/MMC 指令对光驱执行物理激光刻录。**CD-R / DVD-R 属于一次写入介质，物理刻录操作不可撤销**。
- 在刻录同步完成前，你在访达中新增或修改的文件仅暂存于本机（`~/Library/Application Support/MacUDF/staging/`，支持异常退出后自动恢复），**尚未物理写入光盘**；同步失败时软件会自动中止卸载以保护暂存数据，但请务必在确认同步完成后再拔出光驱。
- 本软件目前处于早期公开版本，强烈建议先用空白测试盘完整体验写入与跨平台读取流程；重要档案请务必保留多份备份。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。可选集成的第三方组件声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
