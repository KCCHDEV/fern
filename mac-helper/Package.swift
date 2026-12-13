// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "FernHelper",
    platforms: [.macOS(.v13)],
    targets: [
        .executableTarget(name: "FernHelper"),
        .testTarget(name: "FernHelperTests", dependencies: ["FernHelper"]),
    ]
)
