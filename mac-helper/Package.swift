// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "FernHelper",
    platforms: [.macOS(.v13)],
    targets: [
        .executableTarget(
            name: "FernHelper",
            // Embeds Info.plist: without usage strings macOS kills a process that asks for Calendar access.
            // The path is relative to this package, so build from mac-helper/.
            linkerSettings: [.unsafeFlags(["-Xlinker", "-sectcreate", "-Xlinker", "__TEXT", "-Xlinker", "__info_plist", "-Xlinker", "Sources/FernHelper/Info.plist"])]
        ),
        .testTarget(name: "FernHelperTests", dependencies: ["FernHelper"]),
    ]
)
