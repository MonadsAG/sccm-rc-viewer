//! Stored passwords for agents (`secret_ref: "<name>"`).
//!
//! The owner of the Mac deposits passwords in the login Keychain (service
//! [`keychain::SECRET_SERVICE`], account = name); agents type them by name
//! and never see them. The server loads them into memory at start and again
//! on every `connect`, each time on a thread of its own: reading an item can
//! show a macOS access dialog that nobody answers, and that must never block
//! a run. Typing uses memory only, never the Keychain.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use sccm_rc_core::agent::proto::Command;
use sccm_rc_core::keychain::{self, LookupError};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

/// `secret_ref` name of the session's own logon password; not a stored one.
pub const LOGON: &str = "logon";
/// Longest name.
pub const MAX_NAME: usize = 64;
/// How long `connect` waits for the Keychain before going on without the
/// passwords that are still waiting for approval.
pub const LOAD_WAIT: Duration = Duration::from_secs(3);

/// What a `secret_ref` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretRef {
    /// The session's logon password (0.9.14 behaviour, rate limited).
    Logon,
    /// A stored password, by normalized name.
    Named(String),
}

/// Trimmed and lower-cased, if it is a valid name (`^[a-z0-9._-]{1,64}$`).
pub fn normalize(raw: &str) -> Option<String> {
    let n = raw.trim().to_lowercase();
    let ok = !n.is_empty()
        && n.len() <= MAX_NAME
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    ok.then_some(n)
}

/// A valid name that is not reserved, for storing a password under.
pub fn storable_name(raw: &str) -> Result<String, String> {
    match normalize(raw) {
        Some(n) if n == LOGON => Err(format!(
            "'{LOGON}' is reserved for the session's own logon password"
        )),
        Some(n) => Ok(n),
        None => Err(NAME_RULE.into()),
    }
}

pub const NAME_RULE: &str =
    "a name has 1 to 64 characters: a-z, 0-9, '.', '_' or '-' (upper case is folded to lower case)";

/// Parse a client's `secret_ref`. The error never quotes the value: a client
/// may have put a password there by mistake.
pub fn parse_ref(raw: &str) -> Result<SecretRef, String> {
    match normalize(raw) {
        Some(n) if n == LOGON => Ok(SecretRef::Logon),
        Some(n) => Ok(SecretRef::Named(n)),
        None => Err(bad_ref()),
    }
}

/// The error for a `secret_ref` that is not a valid name (or not a string).
pub fn bad_ref() -> String {
    format!(
        r#"secret_ref must be "logon" or the name of a stored password ({NAME_RULE}); status lists the available names"#
    )
}

/// A password in memory, wiped when dropped (replaced, reloaded, exit).
struct Value(String);

impl Drop for Value {
    fn drop(&mut self) {
        // SAFETY: zero bytes keep the String valid UTF-8; volatile so the
        // write is not optimised away.
        unsafe {
            for b in self.0.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
    }
}

enum Entry {
    Ready(Value),
    /// Read still running: most likely an access dialog nobody answered.
    Waiting,
    /// Access was denied in the dialog.
    Denied,
    /// Read failed otherwise (not UTF-8, other Keychain error).
    Unreadable(LookupError),
}

/// Keychain state as `status` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainState {
    /// Every stored password was read.
    Ok,
    /// At least one is waiting for (or was refused) approval on the Mac.
    NotApproved,
    /// No stored passwords.
    None,
}

impl KeychainState {
    pub fn as_str(self) -> &'static str {
        match self {
            KeychainState::Ok => "ok",
            KeychainState::NotApproved => "not_approved",
            KeychainState::None => "none",
        }
    }
}

type ListFn = dyn Fn() -> Result<Vec<String>, LookupError> + Send + Sync;
type ReadFn = dyn Fn(&str) -> Result<Option<String>, LookupError> + Send + Sync;

/// Where the passwords come from: the Keychain, or a fake in tests.
#[derive(Clone)]
pub struct Source {
    /// Accounts of the stored items, as stored (not normalized).
    pub list: Arc<ListFn>,
    /// One item by its account as listed; may block on a dialog.
    pub read: Arc<ReadFn>,
}

impl Source {
    pub fn keychain() -> Self {
        Self {
            list: Arc::new(keychain::secret_accounts),
            read: Arc::new(keychain::secret_load),
        }
    }

    /// No stored passwords at all.
    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            list: Arc::new(|| Ok(Vec::new())),
            read: Arc::new(|_| Ok(None)),
        }
    }
}

enum Event {
    Listed(Result<Vec<String>, LookupError>),
    Item(String, Result<Option<String>, LookupError>),
    Done,
}

/// The stored passwords in memory.
pub struct Store {
    source: Source,
    wait: Duration,
    entries: BTreeMap<String, Entry>,
    list_error: Option<LookupError>,
    /// The running load, if any; also drained later, so an approval given
    /// after the wait still takes effect.
    loading: Option<UnboundedReceiver<Event>>,
}

impl Store {
    pub fn new(source: Source) -> Self {
        Self::with_wait(source, LOAD_WAIT)
    }

    pub fn with_wait(source: Source, wait: Duration) -> Self {
        Self {
            source,
            wait,
            entries: BTreeMap::new(),
            list_error: None,
            loading: None,
        }
    }

    /// Start loading unless a load is still running (a second one would
    /// only stack another dialog). Does not wait.
    pub fn start(&mut self) {
        if self.loading.is_some() {
            return;
        }
        let (tx, rx) = unbounded_channel();
        let source = self.source.clone();
        let spawned = std::thread::Builder::new()
            .name("stored-passwords".into())
            .spawn(move || {
                let accounts = match (source.list)() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = tx.send(Event::Listed(Err(e)));
                        let _ = tx.send(Event::Done);
                        return;
                    }
                };
                // One account per normalized name (sorted: the first wins).
                let mut named: BTreeMap<String, String> = BTreeMap::new();
                let mut invalid = 0usize;
                for acct in accounts {
                    match normalize(&acct).filter(|n| n != LOGON) {
                        // An account already in normal form wins over
                        // spellings that only differ in case or padding.
                        Some(n) if n == acct => {
                            named.insert(n, acct);
                        }
                        Some(n) => {
                            named.entry(n).or_insert(acct);
                        }
                        None => invalid += 1,
                    }
                }
                if invalid > 0 {
                    // No names: an invalid one may be anything.
                    tracing::warn!(
                        count = invalid,
                        "stored passwords: ignoring items with an invalid or reserved name"
                    );
                }
                if tx
                    .send(Event::Listed(Ok(named.keys().cloned().collect())))
                    .is_err()
                {
                    return;
                }
                for (name, acct) in named {
                    let r = (source.read)(&acct);
                    if tx.send(Event::Item(name, r)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Event::Done);
            });
        match spawned {
            Ok(_) => self.loading = Some(rx),
            Err(e) => tracing::warn!(error = %e, "stored passwords: cannot start loading"),
        }
    }

    /// Load again and wait at most the load wait; whatever is not read by
    /// then stays "not approved" (and is picked up if it arrives later).
    pub async fn reload(&mut self) {
        self.start();
        self.settle().await;
        self.log_state();
    }

    /// Wait (at most the load wait) for a running load to finish; starts
    /// none. `status` uses it so a server that just started does not report
    /// "none" while the first load is still under way.
    pub async fn settle(&mut self) {
        let deadline = tokio::time::Instant::now() + self.wait;
        while let Some(rx) = self.loading.as_mut() {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(ev)) => self.apply(ev),
                // The loader ended without Done (it panicked).
                Ok(None) => self.loading = None,
                Err(_) => break,
            }
        }
    }

    /// Take in what the running load has read so far, without waiting.
    pub fn poll(&mut self) {
        while let Some(rx) = self.loading.as_mut() {
            match rx.try_recv() {
                Ok(ev) => self.apply(ev),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => self.loading = None,
            }
        }
    }

    fn apply(&mut self, ev: Event) {
        match ev {
            Event::Listed(Ok(names)) => {
                // Old values are dropped (wiped); the fresh read decides.
                self.entries = names.into_iter().map(|n| (n, Entry::Waiting)).collect();
                self.list_error = None;
            }
            Event::Listed(Err(e)) => {
                self.entries.clear();
                self.list_error = Some(e);
            }
            Event::Item(name, r) => {
                let entry = match r {
                    Ok(Some(v)) => Entry::Ready(Value(v)),
                    // Deleted between listing and reading.
                    Ok(None) => {
                        self.entries.remove(&name);
                        return;
                    }
                    Err(LookupError::Denied) => Entry::Denied,
                    Err(e) => Entry::Unreadable(e),
                };
                self.entries.insert(name, entry);
            }
            Event::Done => self.loading = None,
        }
    }

    fn log_state(&self) {
        let waiting = self.names(|e| matches!(e, Entry::Waiting | Entry::Denied));
        tracing::info!(
            available = self.available().len(),
            not_approved = waiting.len(),
            keychain = self.state().as_str(),
            "stored passwords loaded"
        );
    }

    fn names(&self, f: impl Fn(&Entry) -> bool) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, e)| f(e))
            .map(|(n, _)| n.as_str())
            .collect()
    }

    /// Names that can be typed now.
    pub fn available(&self) -> Vec<&str> {
        self.names(|e| matches!(e, Entry::Ready(_)))
    }

    pub fn state(&self) -> KeychainState {
        let refused = self.list_error.is_some()
            || self
                .entries
                .values()
                .any(|e| matches!(e, Entry::Waiting | Entry::Denied));
        if refused {
            KeychainState::NotApproved
        } else if self.entries.is_empty() {
            KeychainState::None
        } else {
            KeychainState::Ok
        }
    }

    /// The `status` lines: names only, never a value.
    pub fn status_text(&mut self) -> String {
        self.poll();
        let list = |v: Vec<&str>| {
            if v.is_empty() {
                "none".to_string()
            } else {
                v.join(", ")
            }
        };
        let mut t = format!(
            "stored passwords: {}\nkeychain: {}",
            list(self.available()),
            self.state().as_str()
        );
        let waiting = self.names(|e| matches!(e, Entry::Waiting | Entry::Denied));
        if !waiting.is_empty() {
            t.push_str(&format!(
                " (waiting for \"Always Allow\" on the Mac: {})",
                waiting.join(", ")
            ));
        } else if self.list_error.is_some() {
            t.push_str(" (the Keychain cannot be read)");
        }
        let unreadable = self.names(|e| matches!(e, Entry::Unreadable(_)));
        if !unreadable.is_empty() {
            t.push_str(&format!("\nunreadable: {}", unreadable.join(", ")));
        }
        t
    }

    /// The password stored under `name` (normalized), from memory.
    fn get(&self, name: &str) -> Result<&str, String> {
        match self.entries.get(name) {
            Some(Entry::Ready(v)) => Ok(&v.0),
            Some(Entry::Waiting) => Err(format!(
                "stored password '{name}' is not approved yet: macOS is asking on the Mac whether sccm-rc-mcp may read it. The owner has to click \"Always Allow\" in that dialog on the Mac; then try again (or connect again)."
            )),
            Some(Entry::Denied) => Err(format!(
                "stored password '{name}' is not approved: access was denied on the Mac. The owner has to click \"Always Allow\" in the macOS dialog, which appears again on the next connect."
            )),
            Some(Entry::Unreadable(LookupError::NotUtf8)) => Err(format!(
                "stored password '{name}' cannot be used: it is not valid text. The owner has to store it again."
            )),
            Some(Entry::Unreadable(e)) => Err(format!(
                "stored password '{name}' cannot be read: {}",
                match e {
                    LookupError::Other(code) => format!("Keychain error {code}"),
                    other => other.to_string(),
                }
            )),
            // The requested name is not quoted: it may be a mistyped password.
            None => Err(match &self.list_error {
                Some(LookupError::Denied) => "no stored password with that name: reading the Keychain was denied on the Mac. The owner has to click \"Always Allow\" there; then connect again.".to_string(),
                Some(e) => format!("no stored password with that name: the Keychain cannot be read ({e})"),
                None if self.entries.is_empty() => "no stored password with that name; none are stored. The owner stores one on the Mac with: sccm-rc-mcp secret set <name>".to_string(),
                None => {
                    let mut m = format!(
                        "no stored password with that name; available: {}",
                        match self.available() {
                            v if v.is_empty() => "none".to_string(),
                            v => v.join(", "),
                        }
                    );
                    let waiting = self.names(|e| matches!(e, Entry::Waiting | Entry::Denied));
                    if !waiting.is_empty() {
                        m.push_str(&format!(
                            "; waiting for \"Always Allow\" on the Mac: {}",
                            waiting.join(", ")
                        ));
                    }
                    m
                }
            }),
        }
    }

    /// Replace every [`Command::TypeStoredPassword`] (also in batch steps)
    /// with a secret `TypeText` of that password, tagged with its name for
    /// the audit log. Memory only; nothing reads the Keychain here.
    pub fn resolve(&mut self, cmd: Command) -> Result<Command, String> {
        if !uses_stored_password(&cmd) {
            return Ok(cmd);
        }
        self.poll();
        self.resolve_inner(cmd)
    }

    fn resolve_inner(&self, cmd: Command) -> Result<Command, String> {
        match cmd {
            Command::TypeStoredPassword { name } => {
                let text = self.get(&name)?.to_string();
                Ok(Command::TypeText {
                    text,
                    secret: true,
                    source: None,
                    stored: Some(name),
                })
            }
            Command::Batch { steps } => Ok(Command::Batch {
                steps: steps
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| self.resolve_inner(s).map_err(|e| format!("step {i}: {e}")))
                    .collect::<Result<_, _>>()?,
            }),
            other => Ok(other),
        }
    }

    /// Drop every password from memory (wiped), e.g. at exit.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.loading = None;
    }
}

/// Whether the command (or one of its batch steps) types a stored password.
pub fn uses_stored_password(cmd: &Command) -> bool {
    match cmd {
        Command::TypeStoredPassword { .. } => true,
        Command::Batch { steps } => steps.iter().any(uses_stored_password),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn source(
        items: &'static [(&'static str, Result<Option<&'static str>, LookupError>)],
    ) -> Source {
        Source {
            list: Arc::new(move || Ok(items.iter().map(|(a, _)| a.to_string()).collect())),
            read: Arc::new(move |acct| {
                items
                    .iter()
                    .find(|(a, _)| *a == acct)
                    .map(|(_, r)| r.map(|o| o.map(str::to_string)))
                    .unwrap_or(Ok(None))
            }),
        }
    }

    async fn loaded(src: Source) -> Store {
        let mut s = Store::with_wait(src, Duration::from_secs(5));
        s.reload().await;
        s
    }

    fn typed(cmd: Command) -> (String, Option<String>) {
        match cmd {
            Command::TypeText {
                text,
                secret: true,
                source: None,
                stored,
            } => (text, stored),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn names_are_normalized_and_checked() {
        assert_eq!(normalize("  App.Admin_1-x "), Some("app.admin_1-x".into()));
        assert_eq!(normalize(&"a".repeat(64)), Some("a".repeat(64)));
        for bad in [
            "",
            "   ",
            "a b",
            "ä",
            "a/b",
            "a:b",
            "name!",
            &"a".repeat(65),
        ] {
            assert_eq!(normalize(bad), None, "{bad:?}");
        }
        assert_eq!(parse_ref(" LOGON "), Ok(SecretRef::Logon));
        assert_eq!(parse_ref("logon"), Ok(SecretRef::Logon));
        assert_eq!(
            parse_ref("Shop.Admin"),
            Ok(SecretRef::Named("shop.admin".into()))
        );
        let e = parse_ref("hunter 2!").unwrap_err();
        assert!(!e.contains("hunter"), "{e}");
        assert!(storable_name("logon").unwrap_err().contains("reserved"));
        assert_eq!(storable_name(" Pos-1 "), Ok("pos-1".into()));
        assert!(storable_name("a b").is_err());
    }

    #[tokio::test]
    async fn loads_and_types_from_memory() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[
            ("App.Admin", Ok(Some("pw-1"))),
            ("second", Ok(Some("pw-2"))),
        ];
        let reads = Arc::new(Mutex::new(0usize));
        let r2 = reads.clone();
        let base = source(ITEMS);
        let src = Source {
            list: base.list.clone(),
            read: Arc::new(move |a| {
                *r2.lock().unwrap() += 1;
                (base.read)(a)
            }),
        };
        let mut s = loaded(src).await;
        assert_eq!(s.available(), ["app.admin", "second"]);
        assert_eq!(s.state(), KeychainState::Ok);
        let reads_after_load = *reads.lock().unwrap();
        let (text, stored) = typed(
            s.resolve(Command::TypeStoredPassword {
                name: "app.admin".into(),
            })
            .unwrap(),
        );
        assert_eq!(
            (text.as_str(), stored.as_deref()),
            ("pw-1", Some("app.admin"))
        );
        // Typing never reads the Keychain.
        assert_eq!(*reads.lock().unwrap(), reads_after_load);
        let status = s.status_text();
        assert_eq!(status, "stored passwords: app.admin, second\nkeychain: ok");
        assert!(!status.contains("pw-"), "{status}");
    }

    #[tokio::test]
    async fn unknown_name_lists_the_available_ones_without_quoting_it() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[("a", Ok(Some("x")))];
        let mut s = loaded(source(ITEMS)).await;
        let e = s
            .resolve(Command::TypeStoredPassword {
                name: "hunter2".into(),
            })
            .unwrap_err();
        assert!(e.contains("available: a"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
        let mut none = loaded(Source::empty()).await;
        assert_eq!(none.state(), KeychainState::None);
        assert_eq!(none.status_text(), "stored passwords: none\nkeychain: none");
        let e = none
            .resolve(Command::TypeStoredPassword { name: "a".into() })
            .unwrap_err();
        assert!(e.contains("secret set"), "{e}");
    }

    #[tokio::test]
    async fn denied_and_unreadable_items_are_named_without_values() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[
            ("ok", Ok(Some("pw"))),
            ("denied", Err(LookupError::Denied)),
            ("broken", Err(LookupError::NotUtf8)),
        ];
        let mut s = loaded(source(ITEMS)).await;
        assert_eq!(s.state(), KeychainState::NotApproved);
        let st = s.status_text();
        assert!(
            st.starts_with("stored passwords: ok\nkeychain: not_approved"),
            "{st}"
        );
        assert!(
            st.contains("denied") && st.contains("unreadable: broken"),
            "{st}"
        );
        let e = s
            .resolve(Command::TypeStoredPassword {
                name: "denied".into(),
            })
            .unwrap_err();
        assert!(e.contains("Always Allow"), "{e}");
        let e = s
            .resolve(Command::TypeStoredPassword {
                name: "broken".into(),
            })
            .unwrap_err();
        assert!(e.contains("store it again"), "{e}");
    }

    #[tokio::test]
    async fn a_pending_dialog_does_not_block_and_counts_later() {
        // The read of "slow" blocks like an unanswered access dialog.
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let g2 = gate.clone();
        let src = Source {
            list: Arc::new(|| Ok(vec!["fast".into(), "slow".into()])),
            read: Arc::new(move |a| {
                if a == "slow" {
                    let (open, cv) = &*g2;
                    let mut o = open.lock().unwrap();
                    while !*o {
                        o = cv.wait(o).unwrap();
                    }
                }
                Ok(Some(format!("pw-{a}")))
            }),
        };
        let mut s = Store::with_wait(src, Duration::from_millis(200));
        let t0 = std::time::Instant::now();
        s.reload().await;
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(s.available(), ["fast"]);
        assert_eq!(s.state(), KeychainState::NotApproved);
        let e = s
            .resolve(Command::TypeStoredPassword {
                name: "slow".into(),
            })
            .unwrap_err();
        assert!(e.contains("Always Allow"), "{e}");
        // A second reload does not start another load (no second dialog).
        s.reload().await;
        assert_eq!(s.available(), ["fast"]);
        // The owner clicks Always Allow: available without another connect.
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        for _ in 0..100 {
            s.poll();
            if s.available().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(s.available(), ["fast", "slow"]);
        assert_eq!(s.state(), KeychainState::Ok);
    }

    #[tokio::test]
    async fn reload_picks_up_new_and_drops_deleted_items() {
        let items = Arc::new(Mutex::new(vec![("a".to_string(), "1".to_string())]));
        let (i1, i2) = (items.clone(), items.clone());
        let src = Source {
            list: Arc::new(move || Ok(i1.lock().unwrap().iter().map(|(a, _)| a.clone()).collect())),
            read: Arc::new(move |acct| {
                Ok(i2
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(a, _)| a == acct)
                    .map(|(_, v)| v.clone()))
            }),
        };
        let mut s = loaded(src).await;
        assert_eq!(s.available(), ["a"]);
        *items.lock().unwrap() = vec![("b".into(), "2".into())];
        // Not before the next connect.
        assert_eq!(s.available(), ["a"]);
        s.reload().await;
        assert_eq!(s.available(), ["b"]);
    }

    #[tokio::test]
    async fn invalid_and_reserved_accounts_are_ignored() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[
            ("logon", Ok(Some("x"))),
            ("bad name", Ok(Some("x"))),
            ("Good", Ok(Some("x"))),
            ("Dup", Ok(Some("old"))),
            ("dup", Ok(Some("new"))),
        ];
        let mut s = loaded(source(ITEMS)).await;
        assert_eq!(s.available(), ["dup", "good"]);
        let (text, _) = typed(
            s.resolve(Command::TypeStoredPassword { name: "dup".into() })
                .unwrap(),
        );
        assert_eq!(text, "new");
    }

    #[tokio::test]
    async fn batch_steps_are_resolved_and_errors_numbered() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[("a", Ok(Some("pw")))];
        let mut s = loaded(source(ITEMS)).await;
        let enter = Command::Key {
            combo: "Enter".into(),
            secret: false,
        };
        let got = s
            .resolve(Command::Batch {
                steps: vec![
                    Command::TypeStoredPassword { name: "a".into() },
                    enter.clone(),
                ],
            })
            .unwrap();
        let Command::Batch { steps } = got else {
            panic!()
        };
        assert_eq!(typed(steps[0].clone()).0, "pw");
        assert_eq!(steps[1], enter);
        let e = s
            .resolve(Command::Batch {
                steps: vec![enter, Command::TypeStoredPassword { name: "zz".into() }],
            })
            .unwrap_err();
        assert!(e.starts_with("step 1: "), "{e}");
        // The logon password is not ours to resolve.
        assert_eq!(
            s.resolve(Command::TypeLogonPassword).unwrap(),
            Command::TypeLogonPassword
        );
    }

    #[tokio::test]
    async fn clear_forgets_everything() {
        static ITEMS: &[(&str, Result<Option<&str>, LookupError>)] = &[("a", Ok(Some("pw")))];
        let mut s = loaded(source(ITEMS)).await;
        s.clear();
        assert!(s.available().is_empty());
    }
}
