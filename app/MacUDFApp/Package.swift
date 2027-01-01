// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "MacUDFApp",
    platforms: [
        .macOS(.v15)
    ],
    products: [
        .executable(name: "MacUDFApp", targets: ["MacUDFApp"])
    ],
    targets: [
        .executableTarget(
            name: "MacUDFApp",
            path: "Sources/MacUDFApp"
        ),
        .testTarget(
            name: "MacUDFAppTests",
            dependencies: ["MacUDFApp"],
            path: "Tests/MacUDFAppTests"
        ),
    ]
)
