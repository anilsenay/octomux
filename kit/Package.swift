// swift-tools-version:5.10
import PackageDescription

// Code shared by the Mac app and Octomux for iPhone: reading agent transcripts into chat items, what an agent
// waits for, and the phone protocol's types.
let package = Package(
    name: "OctomuxKit",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [.library(name: "OctomuxKit", targets: ["OctomuxKit"])],
    targets: [
        .target(name: "OctomuxKit", path: "Sources/OctomuxKit"),
        .testTarget(name: "OctomuxKitTests", dependencies: ["OctomuxKit"], path: "Tests/OctomuxKitTests"),
    ]
)
