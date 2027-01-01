import AppKit
import SwiftUI

/// In-popover settings page: groups every preference that used to be scattered over the main view.
struct SettingsPage: View {
    @ObservedObject var controller: MacUDFController

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            section("常规") {
                Toggle("开机时自动启动 MacUDF", isOn: Binding(
                    get: { controller.launchAtLogin },
                    set: { controller.setLaunchAtLogin($0) }
                ))
                Toggle("发送系统通知", isOn: $controller.notificationsEnabled)
                    .help("挂载完成、刻录完成/失败、可以安全取出光盘、光驱断开时发送 macOS 通知")
                Toggle("挂载后自动在访达中打开", isOn: $controller.revealOnMount)
                Toggle("在访达侧边栏显示 Discs 挂载目录", isOn: Binding(
                    get: { controller.inFinderSidebar },
                    set: { controller.setFinderSidebar($0) }
                ))
                .help("把 ~/MacUDF/Discs（在侧边栏显示为 Discs）固定到访达「个人收藏」；启用 macFUSE 5.5+ 本地卷后，已挂载的光盘也会直接出现在访达「位置」栏")
            }

            section("光盘") {
                Toggle("插盘自动挂载为可写 U 盘", isOn: Binding(
                    get: { controller.autoMount },
                    set: { controller.setAutoMount($0) }
                ))
                caption(
                    controller.autoMount
                        ? "插入 UDF 光盘后自动挂载，并拦截 macOS 自带的只读挂载。"
                        : "已关闭：macOS 会按默认方式（只读）打开光盘，需要写入时在主页点「挂载」。"
                )

                row("挂载方式") {
                    Picker("", selection: $controller.backendPref) {
                        ForEach(BackendPreference.allCases) { opt in
                            Text(opt.title).tag(opt)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 190)
                }

                row("自动刻录") {
                    Picker("", selection: $controller.defaultAutoSyncSecs) {
                        Text("仅手动").tag(UInt64(0))
                        Text("停止写入 5 秒后").tag(UInt64(5))
                        Text("停止写入 15 秒后").tag(UInt64(15))
                    }
                    .labelsHidden()
                    .frame(width: 190)
                }
                caption("新挂载的光盘使用这个设置；已挂载的光盘可在主页单独调整。")

                row("新盘默认卷标") {
                    TextField("MACUDF_DISC", text: $controller.formatLabel)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 190)
                }

                Toggle("快速接管新插入的光盘（实验性）", isOn: Binding(
                    get: { controller.fastTakeover },
                    set: { controller.setFastTakeover($0) }
                ))
                caption("插盘后抢在 macOS 检查光盘之前接管光驱，可把等待从 1–3 分钟缩短到几秒。仍在验证中，如遇异常请关闭。")

                row("挂载位置") {
                    Button {
                        controller.openMountRootInFinder()
                    } label: {
                        Label("~/MacUDF/Discs", systemImage: "folder")
                            .font(.caption)
                    }
                    .buttonStyle(.link)
                }
            }

            section("macFUSE 5（原生 FSKit 挂载）") {
                let state = controller.status?.macfuse5State ?? "unknown"
                let installedVer = MacFuseInstaller.installedVersion()
                let isOutdated = installedVer.map {
                    MacFuseInstaller.isVersionOlder($0, than: MacFuseInstaller.recommendedMinVersion)
                } ?? false
                HStack(spacing: 6) {
                    Circle()
                        .fill(state == "ready" ? (isOutdated ? Color.orange : Color.green) : Color.orange)
                        .frame(width: 7, height: 7)
                    Text(macfuseStateTitle(state, version: installedVer))
                        .font(.caption)
                    Spacer()
                }
                if isOutdated, let ver = installedVer {
                    Text("当前 macFUSE \(ver) 较旧，在较新 macOS 上卸载时可能触发 FSKit 扩展崩溃导致弹盘超时，建议更新到 \(MacFuseInstaller.recommendedMinVersion)+。")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                } else {
                    caption("已启用 macFUSE 5.5+ 且开启「macFUSE (local)」时，光盘会作为本地卷直接显示在访达侧边栏「位置」中并支持直接点 ⏏ 安全弹出；未就绪时自动回退内置 NFSv3。")
                }
                if state == "not_installed" {
                    HStack(spacing: 6) {
                        Button("一键安装") { controller.installMacFuseOnline() }
                            .disabled(controller.isBusy)
                        Button("本地安装包…") { controller.installMacFuseFromLocalPicker() }
                            .disabled(controller.isBusy)
                        Button("官网下载") { controller.openMacFuseWebsite() }
                        Spacer()
                    }
                    .controlSize(.small)
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 6) {
                            Button(isOutdated ? "更新到最新版" : "检查更新") { controller.installMacFuseOnline() }
                                .disabled(controller.isBusy)
                            Button("本地安装包…") { controller.installMacFuseFromLocalPicker() }
                                .disabled(controller.isBusy)
                            Button("官网下载") { controller.openMacFuseWebsite() }
                            Spacer()
                        }
                        HStack(spacing: 6) {
                            Button("重新注册扩展") { controller.registerMacFuseExtension() }
                                .disabled(controller.isBusy)
                            Button("打开扩展设置") { controller.openExtensionSettings() }
                            Spacer()
                        }
                    }
                    .controlSize(.small)
                }
            }

            section("诊断") {
                HStack(spacing: 6) {
                    Button {
                        controller.page = .logs
                    } label: {
                        Label("查看运行日志", systemImage: "doc.text.magnifyingglass")
                    }
                    Button {
                        controller.copyDiagnostics()
                    } label: {
                        Label("复制诊断信息", systemImage: "stethoscope")
                    }
                    .help("复制版本、光驱状态和最近日志，方便反馈问题")
                    Button("新手引导") {
                        controller.onboardingStep = 0
                        controller.page = .onboarding
                    }
                    .help("重新查看首次使用引导")
                    Spacer()
                }
                .controlSize(.small)
                let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?"
                let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "?"
                caption("MacUDF \(version)（Build \(build)）· UDF 2.01 + VAT · 自动过滤 .DS_Store / ._*")
            }
        }
        .toggleStyle(.checkbox)
        .font(.caption)
    }

    private func macfuseStateTitle(_ s: String, version: String?) -> String {
        let verSuffix = version.map { "（v\($0)）" } ?? ""
        switch s {
        case "ready": return "已就绪\(verSuffix)"
        case "needs_registration": return "已安装\(verSuffix)，FSKit 扩展未注册"
        case "disabled": return "扩展未在系统设置中开启\(verSuffix)"
        case "not_installed": return "未安装"
        default: return "检测中…"
        }
    }

    private func section<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 7) {
                content()
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color(nsColor: .controlBackgroundColor))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
            )
        }
    }

    private func row<Content: View>(_ label: String, @ViewBuilder content: () -> Content) -> some View {
        HStack {
            Text(label)
                .font(.caption)
            Spacer()
            content()
                .controlSize(.small)
        }
    }

    private func caption(_ text: String) -> some View {
        Text(text)
            .font(.caption2)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }
}
