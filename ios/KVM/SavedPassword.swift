import Foundation
import LocalAuthentication
import Security

/// A computer's login password, kept in this device's Keychain behind Face ID or Touch ID,
/// to type it at the computer's lock screen. It never leaves this device except as the
/// keystrokes sent to that computer, and is lost (to be entered again) if the faces or
/// fingers enrolled here change, or the passcode is turned off.
enum SavedPassword {
    private static let service = "com.marcogaletta.kvm.password"

    enum Failure: Error {
        /// Face ID was cancelled or didn't match.
        case cancelled
        /// No Face ID / Touch ID set up here, or no passcode.
        case unavailable
        case other(OSStatus)
    }

    private static func query(_ id: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: id]
    }

    /// Whether this device can keep one at all.
    static var available: Bool {
        LAContext().canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: nil)
    }

    /// Whether one is saved for that computer. Doesn't ask for Face ID.
    static func exists(for id: String) -> Bool {
        let context = LAContext()
        context.interactionNotAllowed = true
        var q = query(id)
        q[kSecUseAuthenticationContext] = context
        let status = SecItemCopyMatching(q as CFDictionary, nil)
        return status == errSecInteractionNotAllowed || status == errSecSuccess
    }

    static func save(_ password: String, for id: String) throws {
        delete(for: id)
        guard let access = SecAccessControlCreateWithFlags(
            nil, kSecAttrAccessibleWhenPasscodeSetThisDeviceOnly, .biometryCurrentSet, nil) else { throw Failure.unavailable }
        var q = query(id)
        q[kSecAttrAccessControl] = access
        q[kSecValueData] = Data(password.utf8)
        let status = SecItemAdd(q as CFDictionary, nil)
        guard status == errSecSuccess else { throw status == errSecNotAvailable ? Failure.unavailable : Failure.other(status) }
    }

    static func delete(for id: String) {
        SecItemDelete(query(id) as CFDictionary)
    }

    /// Asks for Face ID (showing `reason`) and hands the password over, on the main thread.
    static func read(for id: String, reason: String, _ done: @escaping (Result<String, Failure>) -> Void) {
        let context = LAContext()
        context.localizedReason = reason
        var q = query(id)
        q[kSecReturnData] = true
        q[kSecUseAuthenticationContext] = context
        DispatchQueue.global(qos: .userInitiated).async {
            var item: CFTypeRef?
            let status = SecItemCopyMatching(q as CFDictionary, &item)
            let result: Result<String, Failure>
            if status == errSecSuccess, let data = item as? Data, let password = String(data: data, encoding: .utf8) {
                result = .success(password)
            } else if status == errSecUserCanceled || status == errSecAuthFailed {
                result = .failure(.cancelled)
            } else {
                result = .failure(.other(status))
            }
            DispatchQueue.main.async { done(result) }
        }
    }
}
