// swift-tools-version: 6.0

import PackageDescription

// The iPhone app as a Swift package, built into an unsigned .ipa with xtool (see build.sh).
let package = Package(
    name: "PCTransfer",
    platforms: [
        // Liquid Glass
        .iOS("26.0"),
    ],
    products: [
        // xtool builds the app from the package's one library product
        .library(name: "PCTransfer", targets: ["PCTransfer"]),
    ],
    targets: [
        .target(name: "PCTransfer"),
    ],
    swiftLanguageModes: [.v5]
)
