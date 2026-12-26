//! A private-key passphrase cached until the process exits or it stops matching.
//!
//! On macOS, Windows and Linux the text is copied into one memory page that the
//! system is asked not to swap out (`mlock` / `VirtualLock`). The page then stays
//! read-only until it is dropped, which wipes it. When the system refuses, or the
//! passphrase does not fit, it stays in a `Zeroizing<String>`, which is also what
//! Android, iOS and HarmonyOS use.
//!
//! memsafe is only used in this file. Its docs point secrets to `Secret` because
//! heap types such as `String` are not protected in `MemSafe`. The array below is
//! stored in the page itself, and `Secret` opens the page for every read and aborts
//! the process if it cannot be sealed again.

use zeroize::Zeroizing;

/// Deliberately has no `Debug`, so a passphrase cannot end up in a log.
pub struct HeldPassphrase(Storage);

enum Storage {
    #[cfg(any(windows, macos, linux))]
    Locked(locked::Page),
    Unlocked(Zeroizing<String>),
}

impl HeldPassphrase {
    pub fn new(passphrase: Zeroizing<String>) -> Self {
        #[cfg(any(windows, macos, linux))]
        match locked::page(&passphrase) {
            Ok(page) => return Self(Storage::Locked(page)),
            Err(reason) => log::warn!(
                "private-key passphrase is not locked in memory and may reach swap: {reason}"
            ),
        }
        Self(Storage::Unlocked(passphrase))
    }

    /// A copy in ordinary memory, wiped when the caller drops it.
    pub fn copy(&self) -> Zeroizing<String> {
        match &self.0 {
            #[cfg(any(windows, macos, linux))]
            Storage::Locked(page) => Zeroizing::new(page.as_str().to_owned()),
            Storage::Unlocked(passphrase) => passphrase.clone(),
        }
    }
}

#[cfg(any(windows, macos, linux))]
mod locked {
    use memsafe::type_state::{MemSafe, ReadOnly};

    /// Longest passphrase kept in a locked page, in bytes.
    pub(super) const CAPACITY: usize = 1024;

    pub(super) struct Text {
        len: usize,
        bytes: [u8; CAPACITY],
    }

    impl Text {
        pub(super) fn as_str(&self) -> &str {
            std::str::from_utf8(&self.bytes[..self.len]).expect("copied from a string")
        }
    }

    pub(super) type Page = MemSafe<Text, ReadOnly>;

    /// Locks an empty page first and then writes into it, so the text is never
    /// passed by value.
    pub(super) fn page(passphrase: &str) -> Result<Page, String> {
        if passphrase.len() > CAPACITY {
            return Err(format!("longer than {CAPACITY} bytes"));
        }
        let fill = || {
            let empty = Text {
                len: 0,
                bytes: [0; CAPACITY],
            };
            let mut page = MemSafe::new(empty)?.read_write()?;
            page.len = passphrase.len();
            page.bytes[..passphrase.len()].copy_from_slice(passphrase.as_bytes());
            page.read_only()
        };
        fill().map_err(|error: memsafe::MemoryError| error.to_string())
    }
}

#[cfg(all(test, any(windows, macos, linux)))]
mod tests {
    use super::*;

    fn held(text: &str) -> HeldPassphrase {
        HeldPassphrase::new(Zeroizing::new(text.to_owned()))
    }

    #[test]
    fn passphrase_is_kept_in_a_locked_page() {
        for text in [
            "",
            "correct horse",
            "密码 🔑",
            &"x".repeat(locked::CAPACITY),
        ] {
            let held = held(text);
            assert!(matches!(held.0, Storage::Locked(_)), "{} bytes", text.len());
            assert_eq!(*held.copy(), text);
        }
    }

    #[test]
    fn passphrase_that_does_not_fit_is_kept_whole() {
        let text = "x".repeat(locked::CAPACITY + 1);
        let held = held(&text);
        assert!(matches!(held.0, Storage::Unlocked(_)));
        assert_eq!(*held.copy(), text);
    }

    /// Runs itself again in a process that uses up what the system lets it lock,
    /// so the other tests keep their share.
    #[test]
    fn passphrase_is_kept_when_the_system_refuses_the_lock() {
        const CHILD: &str = "RSSH_TEST_LOCK_LIMIT";
        const NAME: &str =
            "ssh::held_passphrase::tests::passphrase_is_kept_when_the_system_refuses_the_lock";
        if std::env::var_os(CHILD).is_none() {
            let exe = std::env::current_exe().unwrap();
            #[cfg(windows)]
            let mut command = std::process::Command::new(exe);
            #[cfg(any(macos, linux))]
            let mut command = {
                let mut sh = std::process::Command::new("sh");
                sh.args(["-c", r#"ulimit -l 64 && exec "$0" "$@""#])
                    .arg(exe);
                sh
            };
            let output = command
                .args(["--exact", NAME])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            // A wrong NAME would run nothing and still succeed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }

        let mut locked = Vec::new();
        let refused = (0..4096).find_map(|_| {
            let held = held("correct horse");
            match held.0 {
                Storage::Locked(_) => {
                    locked.push(held);
                    None
                }
                Storage::Unlocked(_) => Some(held),
            }
        });
        assert!(!locked.is_empty());
        // Root may lock any amount on Linux.
        if cfg!(linux) && refused.is_none() {
            return;
        }
        let refused = refused.expect("the system never refused");
        assert_eq!(*refused.copy(), "correct horse");
    }
}
