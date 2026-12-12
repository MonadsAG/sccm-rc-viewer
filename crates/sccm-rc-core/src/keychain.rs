//! Optional password storage for the explicit (NTLM) logon, in the user's
//! login Keychain on macOS.
//!
//! Opt-in only: the logon overlay offers a "save password" checkbox, and the
//! App stores the password only after the logon actually succeeded. One item
//! per `DOMAIN\user` (a domain password is the same for every target), as a
//! generic password under [`SERVICE`]. A logon the server rejects deletes the
//! saved item, so a stale password cannot cause repeated failed logons.
//!
//! On other platforms [`AVAILABLE`] is false and every call is a no-op; the
//! overlay then hides the checkbox.
//!
//! The same module reads the *stored passwords* the MCP server types for
//! agents (`secret_ref: "<name>"`): generic passwords under
//! [`SECRET_SERVICE`], account = the name. Only that service is ever listed
//! or read; nothing else in the Keychain is touched.

/// Whether this build can store passwords at all.
pub const AVAILABLE: bool = cfg!(target_os = "macos");

/// Keychain service name of the items (shown as "Name" in Keychain Access).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const SERVICE: &str = "SCCM RC logon";

/// Keychain service of the stored passwords for agents (account = name).
pub const SECRET_SERVICE: &str = "SCCM RC secret";

/// Signature of [`load`], so the overlay can be tested with a fake store.
pub type Lookup = fn(&str) -> Option<String>;

/// Why a saved password could not be read (an item that does not exist is
/// `Ok(None)`, not an error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupError {
    /// Access was denied or cancelled in the macOS dialog.
    Denied,
    /// The saved item is not valid UTF-8.
    NotUtf8,
    /// Any other Keychain error (OSStatus).
    Other(i32),
}

impl std::fmt::Display for LookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LookupError::Denied => f.write_str(
                "access to the saved password was denied in the macOS dialog; allow it (Always Allow) the next time the dialog appears",
            ),
            LookupError::NotUtf8 => f.write_str("the saved password is unreadable; save it again in the viewer"),
            LookupError::Other(code) => write!(f, "cannot read the Keychain (error {code})"),
        }
    }
}

/// Signature of [`load_checked`], so callers can be tested with a fake store.
pub type CheckedLookup = fn(&str) -> Result<Option<String>, LookupError>;

/// The saved password for `account` (`DOMAIN\user`): `Ok(None)` if none is
/// saved, an error if it exists but cannot be read.
#[cfg(target_os = "macos")]
pub fn load_checked(account: &str) -> Result<Option<String>, LookupError> {
    read(SERVICE, &key(account))
}

/// Read one generic password. May block on the macOS access dialog when the
/// item does not trust this program yet (created by another program, or this
/// program was rebuilt): callers that must not hang run it on a thread.
#[cfg(target_os = "macos")]
fn read(service: &str, account: &str) -> Result<Option<String>, LookupError> {
    match security_framework::passwords::get_generic_password(service, account) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(s) => Ok(Some(s)),
            Err(e) => {
                let mut bytes = e.into_bytes();
                wipe(&mut bytes);
                Err(LookupError::NotUtf8)
            }
        },
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(map_err(e.code())),
    }
}

/// The saved password for `account` (`DOMAIN\user`), if there is one.
/// Errors (access denied in the system dialog, ...) are logged and treated
/// as "nothing saved".
#[cfg(target_os = "macos")]
pub fn load(account: &str) -> Option<String> {
    load_checked(account).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "keychain: cannot read the saved password");
        None
    })
}

/// Store (or replace) the password for `account`.
#[cfg(target_os = "macos")]
pub fn save(account: &str, password: &str) {
    match security_framework::passwords::set_generic_password(
        SERVICE,
        &key(account),
        password.as_bytes(),
    ) {
        Ok(()) => tracing::info!(account, "keychain: password saved"),
        Err(e) => tracing::warn!(code = e.code(), "keychain: cannot save the password"),
    }
}

/// Remove the saved password for `account`, if any.
#[cfg(target_os = "macos")]
pub fn delete(account: &str) {
    match security_framework::passwords::delete_generic_password(SERVICE, &key(account)) {
        Ok(()) => tracing::info!(account, "keychain: saved password removed"),
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => {}
        Err(e) => tracing::warn!(code = e.code(), "keychain: cannot remove the password"),
    }
}

/// The accounts (names as stored, not normalized) of all stored passwords
/// for agents. Reads attributes only, never a password, so it shows no
/// access dialog.
#[cfg(target_os = "macos")]
pub fn secret_accounts() -> Result<Vec<String>, LookupError> {
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    let found = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(SECRET_SERVICE)
        .load_attributes(true)
        .limit(Limit::All)
        .search();
    let results = match found {
        Ok(r) => r,
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => return Ok(Vec::new()),
        Err(e) => return Err(map_err(e.code())),
    };
    let mut accounts: Vec<String> = results
        .iter()
        .filter_map(|r| r.simplify_dict())
        // Belt and braces: the query already matches the service exactly.
        .filter(|d| d.get("svce").map(String::as_str) == Some(SECRET_SERVICE))
        .filter_map(|mut d| d.remove("acct"))
        .collect();
    accounts.sort();
    accounts.dedup();
    Ok(accounts)
}

/// The stored password with this account, exactly as listed by
/// [`secret_accounts`]. Can block on the access dialog (see [`read`]).
#[cfg(target_os = "macos")]
pub fn secret_load(account: &str) -> Result<Option<String>, LookupError> {
    read(SECRET_SERVICE, account)
}

/// Store (or replace) a password for agents under `account`.
#[cfg(target_os = "macos")]
pub fn secret_save(account: &str, password: &str) -> Result<(), LookupError> {
    security_framework::passwords::set_generic_password(
        SECRET_SERVICE,
        account,
        password.as_bytes(),
    )
    .map_err(|e| map_err(e.code()))
}

/// Remove the password for agents under `account`; `Ok(false)` if there was
/// none.
#[cfg(target_os = "macos")]
pub fn secret_delete(account: &str) -> Result<bool, LookupError> {
    match security_framework::passwords::delete_generic_password(SECRET_SERVICE, account) {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => Ok(false),
        Err(e) => Err(map_err(e.code())),
    }
}

#[cfg(target_os = "macos")]
fn map_err(code: i32) -> LookupError {
    if code == ERR_USER_CANCELED || code == ERR_AUTH_FAILED {
        LookupError::Denied
    } else {
        LookupError::Other(code)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn secret_accounts() -> Result<Vec<String>, LookupError> {
    Ok(Vec::new())
}

#[cfg(not(target_os = "macos"))]
pub fn secret_load(_account: &str) -> Result<Option<String>, LookupError> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
pub fn secret_save(_account: &str, _password: &str) -> Result<(), LookupError> {
    Err(LookupError::Other(0))
}

#[cfg(not(target_os = "macos"))]
pub fn secret_delete(_account: &str) -> Result<bool, LookupError> {
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
pub fn load(_account: &str) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn load_checked(_account: &str) -> Result<Option<String>, LookupError> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
pub fn save(_account: &str, _password: &str) {}

#[cfg(not(target_os = "macos"))]
pub fn delete(_account: &str) {}

/// `errSecItemNotFound`.
#[cfg(target_os = "macos")]
const ERR_ITEM_NOT_FOUND: i32 = -25300;
/// `errSecUserCanceled`: Deny in the access dialog.
#[cfg(target_os = "macos")]
const ERR_USER_CANCELED: i32 = -128;
/// `errSecAuthFailed`.
#[cfg(target_os = "macos")]
const ERR_AUTH_FAILED: i32 = -25293;

/// Item key for an account: Windows treats `DOMAIN\user` case-insensitively,
/// so `corp\Alice` and `CORP\alice` share one item.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn key(account: &str) -> String {
    account.trim().to_lowercase()
}

#[cfg(target_os = "macos")]
fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: plain byte write; volatile so it is not optimised away.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_ignores_case_and_padding() {
        assert_eq!(key(" CORP\\Alice "), "corp\\alice");
        assert_eq!(key("corp\\alice"), key("CORP\\ALICE"));
    }

    /// Writes to the real login Keychain: `cargo test -p sccm-rc-viewer -- --ignored keychain`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn roundtrip_in_the_real_keychain() {
        let acct = "EXAMPLE\\sccm-rc-selftest";
        delete(acct);
        assert_eq!(load(acct), None);
        save(acct, "first");
        save("example\\SCCM-RC-SELFTEST", "second"); // same item, replaced
        assert_eq!(load(acct).as_deref(), Some("second"));
        delete(acct);
        assert_eq!(load(acct), None);
    }

    /// Writes to the real login Keychain: `cargo test -p sccm-rc-core -- --ignored keychain`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn stored_secret_roundtrip_in_the_real_keychain() {
        let acct = "sccm-rc-selftest.secret";
        secret_delete(acct).unwrap();
        assert!(!secret_accounts().unwrap().iter().any(|a| a == acct));
        assert_eq!(secret_load(acct), Ok(None));
        secret_save(acct, "first").unwrap();
        secret_save(acct, "second").unwrap(); // same item, replaced
        assert!(secret_accounts().unwrap().iter().any(|a| a == acct));
        assert_eq!(secret_load(acct).unwrap().as_deref(), Some("second"));
        // The logon service is a different item.
        assert_eq!(load(acct), None);
        assert_eq!(secret_delete(acct), Ok(true));
        assert_eq!(secret_delete(acct), Ok(false));
        assert!(!secret_accounts().unwrap().iter().any(|a| a == acct));
    }
}
