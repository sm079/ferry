import Foundation
import Security

/// The pairing with the PC, kept in the Keychain as well as in the app's own files.
///
/// Keychain items outlive the app: after Ferry is deleted and installed again (signed with the
/// same Apple ID), it still has its device ID and token, so it doesn't have to pair again.
enum PairingKeychain {
    struct Pairing: Codable {
        var deviceID: String
        var token: String?
        var pcName: String?
    }

    private static let service = "dev.pctransfer.app"
    private static let account = "pairing"

    private static var query: [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: service,
         kSecAttrAccount as String: account]
    }

    static func load() -> Pairing? {
        var q = query
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &result) == errSecSuccess, let data = result as? Data else {
            return nil
        }
        return try? JSONDecoder().decode(Pairing.self, from: data)
    }

    static func save(_ pairing: Pairing) {
        guard let data = try? JSONEncoder().encode(pairing) else { return }
        // readable after the first unlock, so background syncs can use it too
        let attributes: [String: Any] = [kSecValueData as String: data,
                                         kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlock]
        if SecItemUpdate(query as CFDictionary, attributes as CFDictionary) == errSecItemNotFound {
            SecItemAdd(query.merging(attributes) { $1 } as CFDictionary, nil)
        }
    }
}
