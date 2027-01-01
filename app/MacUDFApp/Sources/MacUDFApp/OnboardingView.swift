import AppKit
import SwiftUI

/// First-launch guide shown inside the popover (3 short steps, can be skipped).
struct OnboardingPage: View {
    @ObservedObject var controller: MacUDFController

    private let steps = 3

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 6) {
                ForEach(0..<steps, id: \.self) { i in
                    Capsule()
                        .fill(i <= controller.onboardingStep ? Color.accentColor : Color.primary.opacity(0.12))
                        .frame(height: 4)
                }
            }

            Group {
                switch controller.onboardingStep {
                case 0: welcome
                case 1: setup
                default: tips
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            HStack {
                if controller.onboardingStep > 0 {
                    Button("上一步") { controller.onboardingStep -= 1 }
                        .buttonStyle(.bordered)
                } else {
                    Button("跳过") { controller.finishOnboarding() }
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if controller.onboardingStep < steps - 1 {
                    Button("下一步") { controller.onboardingStep += 1 }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                } else {
                    Button("开始使用") { controller.finishOnboarding() }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                }
            }
            .controlSize(.regular)
        }
        .font(.caption)
    }

    private var welcome: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("欢迎使用 MacUDF")
                .font(.title3.weight(.semibold))
            Text("把 CD-R / DVD-R 当 U 盘用：插入光盘后，直接在访达里拖入、修改、删除文件，MacUDF 会在后台自动刻录到光盘。")
                .fixedSize(horizontal: false, vertical: true)
            feature("opticaldisc", "插盘自动挂载", "UDF 光盘插入后自动以可写方式打开；空白盘可一键初始化。")
            feature("arrow.triangle.2.circlepath", "后台自动刻录", "停止写入几秒后自动合并刻录，断电或拔线也能从上次状态恢复。")
            feature("eject", "弹出即可带走", "弹出前会先把改动写入光盘；需要给 Windows 读取时可以关闭会话。")
        }
    }

    private var setup: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("推荐设置")
                .font(.title3.weight(.semibold))
            Toggle("开机时自动启动 MacUDF", isOn: Binding(
                get: { controller.launchAtLogin },
                set: { controller.setLaunchAtLogin($0) }
            ))
            .toggleStyle(.checkbox)
            HStack {
                Toggle("接收系统通知（挂载、刻录完成、可以取出光盘）", isOn: Binding(
                    get: { controller.notificationsEnabled },
                    set: { on in
                        if on { controller.requestNotificationPermission() } else { controller.notificationsEnabled = false }
                    }
                ))
                .toggleStyle(.checkbox)
            }
            Toggle("在访达侧边栏显示「MacUDF 光盘」文件夹", isOn: Binding(
                get: { controller.inFinderSidebar },
                set: { controller.setFinderSidebar($0) }
            ))
            .toggleStyle(.checkbox)

            Divider()
            let mf = controller.status?.macfuse5State ?? "unknown"
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: mf == "ready" ? "checkmark.seal.fill" : "puzzlepiece.extension")
                    .foregroundStyle(mf == "ready" ? Color.green : Color.accentColor)
                VStack(alignment: .leading, spacing: 4) {
                    Text(mf == "ready" ? "macFUSE 5 已就绪，将使用原生 FSKit 挂载" : "可选：安装 macFUSE 5 获得原生挂载体验")
                        .font(.caption.weight(.medium))
                    Text("不安装也能用：MacUDF 会自动使用内置 NFSv3 读写光盘。")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    if mf == "not_installed" {
                        Button("一键安装 macFUSE 5") { controller.installMacFuseOnline() }
                            .controlSize(.small)
                            .disabled(controller.isBusy)
                    } else if mf != "ready" && mf != "unknown" {
                        Button("注册 macFUSE 扩展") { controller.registerMacFuseExtension() }
                            .controlSize(.small)
                            .disabled(controller.isBusy)
                    }
                }
            }
        }
    }

    private var tips: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("几个小提示")
                .font(.title3.weight(.semibold))
            feature("hourglass", "插盘后请稍等", "macOS 会先检查光盘，遇到难读的光盘可能需要 1–3 分钟，面板会显示进度。")
            feature("cursorarrow.click.2", "右键菜单栏图标", "快速打开访达、立即同步、弹出或查看日志。")
            feature("gearshape", "设置与日志", "面板底部的「设置」「日志」可随时调整偏好、查看运行记录（⌘, / ⌘L）。")
            feature("exclamationmark.shield", "刻录时别拔线", "刻录中 MacUDF 会阻止 Mac 睡眠；看到「光盘已同步」后再弹出最安全。")
        }
    }

    private func feature(_ icon: String, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: icon)
                .foregroundStyle(Color.accentColor)
                .frame(width: 18)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.caption.weight(.semibold))
                Text(detail)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}
