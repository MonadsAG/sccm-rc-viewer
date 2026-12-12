//! `sccm-rc-mcp secret set|list|delete`: manage the stored passwords for
//! agents from a terminal (macOS Keychain, service `SCCM RC secret`). Items
//! saved here are created by `sccm-rc-mcp` itself, so the server reads them
//! without any access dialog.

use std::io::{IsTerminal, Read};

use clap::Subcommand;
use sccm_rc_core::keychain;

use crate::secrets::{normalize, storable_name};

#[derive(Subcommand)]
pub enum SecretCmd {
    /// Store (or replace) a password. Asks twice without echo on a terminal;
    /// otherwise reads it from stdin (one trailing newline is dropped).
    Set { name: String },
    /// List the names of the stored passwords (never the values).
    List,
    /// Remove a stored password.
    Delete { name: String },
}

/// Run a `secret` subcommand; the process exit code.
pub fn run(cmd: SecretCmd) -> i32 {
    match exec(cmd) {
        Ok(msg) => {
            if !msg.is_empty() {
                println!("{msg}");
            }
            0
        }
        Err(e) => {
            eprintln!("sccm-rc-mcp secret: {e}");
            1
        }
    }
}

fn exec(cmd: SecretCmd) -> Result<String, String> {
    if !keychain::AVAILABLE {
        return Err("stored passwords need the macOS Keychain".into());
    }
    let accounts = || keychain::secret_accounts().map_err(|e| format!("cannot list: {e}"));
    match cmd {
        SecretCmd::List => {
            let mut names: Vec<String> = accounts()?
                .iter()
                .filter_map(|a| normalize(a))
                .filter(|n| n != crate::secrets::LOGON)
                .collect();
            names.sort();
            names.dedup();
            Ok(names.join("\n"))
        }
        SecretCmd::Delete { name } => {
            let name = normalize(&name).ok_or(crate::secrets::NAME_RULE)?;
            let mut n = 0;
            for a in accounts()? {
                if normalize(&a).as_deref() == Some(name.as_str())
                    && keychain::secret_delete(&a).map_err(|e| format!("cannot delete: {e}"))?
                {
                    n += 1;
                }
            }
            if n == 0 {
                return Err(format!("no stored password named '{name}'"));
            }
            Ok(format!("stored password '{name}' deleted"))
        }
        SecretCmd::Set { name } => {
            let name = storable_name(&name)?;
            let mut pw = read_password(&name)?;
            // Other spellings of the same name (e.g. written by another
            // program with upper case) would shadow or duplicate this one.
            for a in accounts()? {
                if a != name && normalize(&a).as_deref() == Some(name.as_str()) {
                    let _ = keychain::secret_delete(&a);
                }
            }
            let r = keychain::secret_save(&name, &pw).map_err(|e| format!("cannot save: {e}"));
            wipe(&mut pw);
            r?;
            Ok(format!(
                "stored password '{name}' saved; a running server can type it after its next connect"
            ))
        }
    }
}

fn read_password(name: &str) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        let mut first = prompt(&format!("Password for '{name}': "))?;
        let mut second = prompt("Repeat: ")?;
        let same = first == second;
        wipe(&mut second);
        if !same {
            wipe(&mut first);
            return Err("the two entries differ; nothing saved".into());
        }
        if first.is_empty() {
            return Err("empty password; nothing saved".into());
        }
        Ok(first)
    } else {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|_| "cannot read the password from stdin (not UTF-8?)".to_string())?;
        let keep = s
            .strip_suffix("\r\n")
            .or_else(|| s.strip_suffix('\n'))
            .map_or(s.len(), str::len);
        // Truncating keeps the bytes in place; wipe them below via the clone.
        let pw = s[..keep].to_string();
        wipe(&mut s);
        if pw.is_empty() {
            return Err("empty password on stdin; nothing saved".into());
        }
        Ok(pw)
    }
}

/// Read a line from the terminal without echo.
#[cfg(target_os = "macos")]
fn prompt(label: &str) -> Result<String, String> {
    use std::io::Write;
    let mut err = std::io::stderr();
    let _ = write!(err, "{label}");
    let _ = err.flush();
    let fd = libc::STDIN_FILENO;
    // SAFETY: plain termios calls on stdin with a zeroed struct to fill in.
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut old) } != 0 {
        return Err("cannot switch off echo on this terminal".into());
    }
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
        return Err("cannot switch off echo on this terminal".into());
    }
    let mut line = String::new();
    let r = std::io::stdin().read_line(&mut line);
    // SAFETY: restores the settings read above.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
    r.map_err(|e| format!("cannot read the password: {e}"))?;
    let keep = line.trim_end_matches(['\r', '\n']).len();
    let pw = line[..keep].to_string();
    wipe(&mut line);
    Ok(pw)
}

#[cfg(not(target_os = "macos"))]
fn prompt(_label: &str) -> Result<String, String> {
    Err("stored passwords need the macOS Keychain".into())
}

fn wipe(s: &mut str) {
    // SAFETY: zero bytes keep the string valid UTF-8.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
}
