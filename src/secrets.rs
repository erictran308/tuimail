//! Passwords: kept in the system's keychain, asked for each start, or
//! printed by a command of yours; for accounts that sign in with Microsoft
//! or Google here (`oauth.rs`), the refresh token instead, in the keychain,
//! and access tokens got with it, in memory. Never written to a file by
//! tuimail, never on a command line, never in a message or log.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, watch};

use crate::account::{Account, Auth, PasswordFrom};
use crate::keychain;
use crate::oauth::{self, Tokens};
use crate::text;

/// How long a password command may take without a terminal (with one, at
/// start, it may wait for you to unlock something).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the system's question to unlock the keychain may stay open
/// before tuimail asks for the password itself (short in tests).
const UNLOCK_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};
/// A command's output past this is refused, not read.
const MAX_OUTPUT: u64 = 64 * 1024;

/// A password or token. Its `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// The keychain entry of an account's refresh token: its own, apart from
/// the password's, so one is never sent as the other (to the provider as a
/// refresh token, or to a server as a password) when an account changes
/// how it logs in.
pub fn token_key(id: &str) -> String {
    format!("{id}#refresh-token")
}

/// Runs `argv` (a full path and its arguments, no shell) and returns the
/// first line it prints. With `interactive`, it shares the terminal (before
/// tuimail takes it over), so a program can ask to be unlocked; otherwise it
/// gets no input and its errors are thrown away.
pub async fn run_command(argv: &[String], interactive: bool) -> Result<Secret> {
    let program = argv.first().context("password_command is empty")?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(&argv[1..])
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    // Not wherever tuimail was started: a script there could be picked up
    // by the program as its own.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    if interactive {
        command.stdin(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        command.stdin(Stdio::null()).stderr(Stdio::null());
    }
    let shown = text::one_line(program, 80);
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot run {shown}"))?;
    let mut stdout = child.stdout.take().context("no output")?;
    let timeout = if interactive {
        INTERACTIVE_TIMEOUT
    } else {
        COMMAND_TIMEOUT
    };
    let run = async {
        let mut out = Vec::new();
        (&mut stdout)
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut out)
            .await?;
        let status = child.wait().await?;
        anyhow::Ok((out, status))
    };
    let (out, status) = tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| anyhow!("{shown} took too long"))??;
    if !status.success() {
        bail!("{shown} failed ({status})");
    }
    if out.len() as u64 > MAX_OUTPUT {
        bail!("{shown} printed too much to be a password");
    }
    let text =
        String::from_utf8(out).map_err(|_| anyhow!("{shown} printed something that isn't text"))?;
    let line = text.lines().next().unwrap_or("").trim_end_matches('\r');
    if line.is_empty() {
        bail!("{shown} printed no password");
    }
    Ok(Secret(line.to_string()))
}

/// An account's password, shared by its connections: found once, asked
/// for again when the server refuses it.
#[derive(Clone)]
pub struct Credentials {
    account: Arc<Account>,
    id: String,
    /// Held only a moment, never while finding one.
    secret: Arc<std::sync::Mutex<Option<Secret>>>,
    /// The keychain can be used.
    keychain: bool,
    /// The server refused the password: none is read from the keychain (nor
    /// a command run) until one is typed or the user tries again (R), so a
    /// wrong password isn't tried again and again (which can lock the
    /// account).
    keychain_refused: Arc<AtomicBool>,
    /// Counts the times the keychain may be tried anew: a password typed, a
    /// sign-in, or the user trying again (R).
    tries: Arc<AtomicU64>,
    /// The try at which the keychain was locked and not unlocked when the
    /// system asked, or a save failed: it isn't used for this account until
    /// the next, or the system would ask (or tuimail complain) at every
    /// check.
    locked_at: Arc<AtomicU64>,
    /// What's known of the keychain's own.
    held: Arc<std::sync::Mutex<Held>>,
    /// What the server last took, or the account was saved with unchecked:
    /// saved when the keychain can be tried again.
    accepted: Arc<std::sync::Mutex<Option<Secret>>>,
    /// Counts the passwords typed and sign-ins made: one ends a wait for
    /// the keychain, whose answer isn't needed any more.
    typed: Arc<watch::Sender<u64>>,
    /// Told when a password couldn't be saved in the keychain.
    report: Arc<dyn Fn(String) + Send + Sync>,
    /// Signing in here: the tokens got, the access token renewed with the
    /// refresh token when it runs out; held only a moment (never while a
    /// refresh is out), with how many sign-ins set them, so a refresh that
    /// ends after a sign-in doesn't replace its tokens.
    tokens: Arc<std::sync::Mutex<(u64, Option<Tokens>)>>,
    /// The account was removed: a login or a send still out keeps nothing.
    removed: Arc<AtomicBool>,
    /// Held while finding the password or refreshing: once for all the
    /// account's connections.
    refreshing: Arc<Mutex<()>>,
}

/// What's known of an account's entry in the keychain, changed all at once.
#[derive(Default)]
struct Held {
    /// What it holds: not saved again.
    known: Option<Secret>,
    /// What the server last refused: bad too, if it's found there or a save
    /// of it ends later.
    refused: Option<Secret>,
    /// The server refused what it holds: R doesn't read it again either.
    bad: bool,
}

/// No password is known: tuimail must ask.
#[derive(Debug)]
pub struct NeedPassword;

impl std::fmt::Display for NeedPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the password is needed")
    }
}

impl std::error::Error for NeedPassword {}

impl Credentials {
    pub fn new(account: Arc<Account>, keychain: bool) -> Self {
        let id = account.id();
        Self {
            account,
            id,
            secret: Arc::new(std::sync::Mutex::new(None)),
            keychain,
            keychain_refused: Arc::new(AtomicBool::new(false)),
            tries: Arc::new(AtomicU64::new(1)),
            locked_at: Arc::new(AtomicU64::new(0)),
            held: Arc::default(),
            accepted: Arc::new(std::sync::Mutex::new(None)),
            typed: Arc::new(watch::Sender::new(0)),
            report: Arc::new(|_| {}),
            tokens: Arc::new(std::sync::Mutex::new((0, None))),
            removed: Arc::new(AtomicBool::new(false)),
            refreshing: Arc::new(Mutex::new(())),
        }
    }

    /// Has `report` told when a password couldn't be saved in the keychain.
    pub fn reporting(mut self, report: impl Fn(String) + Send + Sync + 'static) -> Self {
        self.report = Arc::new(report);
        self
    }

    /// The keychain entry for what this account keeps there: its password,
    /// or its refresh token when it signs in here ([`token_key`]).
    pub fn keychain_key(&self) -> String {
        if self.signs_in() {
            token_key(&self.id)
        } else {
            self.id.clone()
        }
    }

    fn tokens(&self) -> std::sync::MutexGuard<'_, (u64, Option<Tokens>)> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_refused(&self) -> bool {
        self.keychain_refused.load(Ordering::SeqCst)
    }

    fn set_refused(&self, refused: bool) {
        self.keychain_refused.store(refused, Ordering::SeqCst);
    }

    fn is_locked(&self) -> bool {
        self.locked_at.load(Ordering::SeqCst) == self.tries.load(Ordering::SeqCst)
    }

    /// The keychain may be tried again.
    fn try_again(&self) {
        self.tries.fetch_add(1, Ordering::SeqCst);
    }

    fn set_locked_at(&self, tries: u64) {
        // An older try that ends late doesn't undo a newer one.
        self.locked_at.fetch_max(tries, Ordering::SeqCst);
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn accepted(&self) -> std::sync::MutexGuard<'_, Option<Secret>> {
        self.accepted.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn secret(&self) -> std::sync::MutexGuard<'_, Option<Secret>> {
        self.secret.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What the keychain holds for this account, as [`Self::in_keychain`].
    /// The user trying again (R) while it was out has it read anew.
    async fn read_keychain(&self, typed: watch::Receiver<u64>) -> Result<Option<Option<Secret>>> {
        let read = loop {
            let tries = self.tries.load(Ordering::SeqCst);
            let read = keychain::get(self.keychain_key());
            match self.in_keychain(typed.clone(), read).await {
                Err(e)
                    if e.is::<keychain::Locked>() && tries != self.tries.load(Ordering::SeqCst) => {
                }
                read => break read?,
            }
        };
        Ok(read.map(|found| found.filter(|secret| self.found(secret))))
    }

    /// The keychain holds `secret`. Not to be used if the server refused it
    /// already, when it was typed.
    fn found(&self, secret: &Secret) -> bool {
        let mut held = self.held();
        held.bad = held.refused.as_ref() == Some(secret);
        held.known = (!held.bad).then(|| secret.clone());
        if held.bad {
            self.set_refused(true);
        }
        !held.bad
    }

    /// Waits for `work` in the keychain: at most [`UNLOCK_WAIT`], since the
    /// system may ask to unlock it and wait for ever, and only until a
    /// password is typed or a sign-in made (`typed`, watched from before
    /// what's known was looked at): then `None`. One that's locked, or that
    /// time, is `Locked`, and it isn't tried again (`locked_at`).
    async fn in_keychain<T>(
        &self,
        mut typed: watch::Receiver<u64>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        let tries = self.tries.load(Ordering::SeqCst);
        if self.is_locked() {
            return Err(anyhow!(keychain::Locked("the keychain is locked".into())));
        }
        let result = tokio::select! {
            biased;
            _ = typed.changed() => return Ok(None),
            result = tokio::time::timeout(UNLOCK_WAIT, work) => result.unwrap_or_else(|_| {
                Err(anyhow!(keychain::Locked("the keychain didn't answer".into())))
            }),
        };
        if result.as_ref().is_err_and(|e| e.is::<keychain::Locked>()) {
            self.set_locked_at(tries);
        }
        result.map(Some)
    }

    /// Whether the password comes from a command: run once and kept, or,
    /// for OAuth2, run for each login (tokens expire).
    fn uses_command(&self) -> bool {
        self.account.password == PasswordFrom::Command
            || (self.account.auth == Auth::Oauth2 && !self.signs_in())
    }

    /// Whether the account signs in with Microsoft or Google here: its
    /// "password" is a token got with the refresh token.
    pub fn signs_in(&self) -> bool {
        oauth::built_in(&self.account)
    }

    /// Whether the keychain keeps this account's password.
    pub fn uses_keychain(&self) -> bool {
        self.keychain && self.account.password == PasswordFrom::Keychain && !self.uses_command()
    }

    /// The password to log in with: kept in memory, else from the
    /// keychain, else the command's; `NeedPassword` if it must be asked.
    pub async fn get(&self) -> Result<Secret> {
        if self.signs_in() {
            return self.access_token().await;
        }
        // After a refusal, no login until the user asks again (R): trying
        // the same refused password at every check can lock the account.
        if self.uses_command() && self.is_refused() {
            return Err(anyhow!(NeedPassword));
        }
        if self.uses_command() && self.account.auth == Auth::Oauth2 {
            // A token may be short-lived: the command is asked each time.
            return run_command(&self.account.password_command, false).await;
        }
        let _one = self.refreshing.lock().await;
        let typed = self.typed.subscribe();
        let known = self.secret().clone();
        if let Some(secret) = known {
            return Ok(secret);
        }
        let found = if self.uses_command() {
            // Refused while this waited its turn.
            if self.is_refused() {
                return Err(anyhow!(NeedPassword));
            }
            // It ran at start, with the terminal: again only if that failed,
            // or its password was refused and the user asked again (R).
            Some(run_command(&self.account.password_command, false).await?)
        } else if self.uses_keychain() && !self.is_refused() {
            self.read_keychain(typed).await?.flatten()
        } else {
            None
        };
        let mut kept = self.secret();
        // One typed while that was out stays.
        if kept.is_none() {
            *kept = found;
        }
        kept.clone().ok_or_else(|| anyhow!(NeedPassword))
    }

    /// An access token: the one in memory while it lasts, else a new one
    /// for the refresh token (in memory, else the keychain's).
    /// `NeedPassword` if there's none, or the provider took it back: the
    /// user signs in again.
    async fn access_token(&self) -> Result<Secret> {
        if self.is_refused() {
            return Err(anyhow!(NeedPassword));
        }
        // One refresh at a time: the account's connections wait for it
        // rather than each making its own.
        let _one = self.refreshing.lock().await;
        // Again: the refresh waited for may have found the sign-in taken
        // back, and the revoked token mustn't be tried once more.
        if self.is_refused() {
            return Err(anyhow!(NeedPassword));
        }
        let typed = self.typed.subscribe();
        let (signed_in, refresh) = {
            let kept = self.tokens();
            if let Some(tokens) = kept.1.as_ref().filter(|t| t.fresh()) {
                return Ok(tokens.access.clone());
            }
            (kept.0, kept.1.as_ref().and_then(|t| t.refresh.clone()))
        };
        let refresh = match refresh {
            Some(refresh) => refresh,
            None if self.uses_keychain() => match self.read_keychain(typed).await? {
                Some(kept) => kept.ok_or_else(|| anyhow!(NeedPassword))?,
                // Signed in while the keychain was out: those tokens.
                None => {
                    return (self.tokens().1.as_ref())
                        .map(|t| t.access.clone())
                        .ok_or_else(|| anyhow!(NeedPassword));
                }
            },
            None => return Err(anyhow!(NeedPassword)),
        };
        let client = oauth::client_for(&self.account)
            .ok_or_else(|| anyhow!("this account can't sign in: see OAuth2 in tuimail's README"))?;
        let result = oauth::refresh(&client, &refresh).await;
        let mut kept = self.tokens();
        // Signed in again while this was out: those tokens stay.
        if kept.0 != signed_in {
            return (kept.1.as_ref())
                .map(|t| t.access.clone())
                .ok_or_else(|| anyhow!(NeedPassword));
        }
        match result {
            Ok(mut tokens) => {
                // Not every refresh brings a new refresh token.
                if tokens.refresh.is_none() {
                    tokens.refresh = Some(refresh);
                }
                drop(kept);
                Ok(self.renewed(signed_in, tokens))
            }
            Err(e) if e.downcast_ref::<oauth::SignInAgain>().is_some() => {
                kept.1 = None;
                self.held().known = None;
                self.set_refused(true);
                Err(anyhow!(NeedPassword))
            }
            Err(e) => Err(e),
        }
    }

    /// Uses `tokens`, renewed from those of the sign-in `signed_in`, unless
    /// there's been another. The access token to use.
    fn renewed(&self, signed_in: u64, tokens: Tokens) -> Secret {
        let access = tokens.access.clone();
        let old = {
            let mut kept = self.tokens();
            if kept.0 != signed_in
                && let Some(newer) = &kept.1
            {
                return newer.access.clone();
            }
            kept.1.replace(tokens)
        };
        // From a sign-in the server took: kept in its place.
        let accepted = self.accepted().clone();
        if accepted.is_some() && accepted == old.map(|t| t.access) {
            self.remember(&access);
        }
        access
    }

    /// Uses the tokens of a sign-in from now on.
    pub fn set_tokens(&self, tokens: Tokens) {
        let mut kept = self.tokens();
        kept.0 += 1;
        kept.1 = Some(tokens);
        self.set_refused(false);
        self.try_again();
        self.typed.send_modify(|n| *n += 1);
    }

    /// Uses `secret` from now on (typed in tuimail).
    pub fn set(&self, secret: Secret) {
        *self.secret() = Some(secret);
        self.set_refused(false);
        self.try_again();
        self.typed.send_modify(|n| *n += 1);
    }

    /// The user asks to try again (R): a password command is run again
    /// after a refusal, and so is the keychain read, unless its own password
    /// was the one refused; one that was locked is tried again, with what it
    /// couldn't be given. Whether a refusal had kept it from being read, and
    /// it's read now.
    pub fn retry(&self) -> bool {
        self.try_again();
        let mut anew = false;
        if self.uses_command() || self.signs_in() || !self.held().bad {
            anew = self.uses_keychain() && self.is_refused();
            self.set_refused(false);
        }
        let accepted = self.accepted().clone();
        if let Some(used) = accepted {
            self.remember(&used);
        }
        anew
    }

    /// The server refused `used`: it's forgotten, and tuimail asks, with
    /// nothing read from the keychain nor any password command run until the
    /// user tries again ([`Self::retry`]). Only if it's still the one in
    /// use: a password typed, or a sign-in made, while that login was out
    /// stays. (A command's OAuth2 token isn't kept, so there's nothing to
    /// tell by: any refusal counts.)
    pub fn refused(&self, used: &Secret) {
        self.accepted().take_if(|s| s == used);
        {
            let mut held = self.held();
            held.bad |= held.known.take_if(|s| s == used).is_some();
            held.refused = Some(used.clone());
        }
        // With none in use, another connection's refusal was noted already,
        // and R may have it looked up anew.
        if self.signs_in() {
            let mut kept = self.tokens();
            if kept.1.as_ref().is_some_and(|t| t.access == *used) {
                kept.1 = None;
                self.set_refused(true);
            }
            return;
        }
        let each_time = self.uses_command() && self.account.auth == Auth::Oauth2;
        // Held until it's marked: another connection finding none would
        // look the same one up again.
        let mut kept = self.secret();
        if kept.take_if(|s| s == used).is_some() || each_time {
            self.set_refused(true);
        }
    }

    /// What the keychain is to keep, now that the server took `used`
    /// ([`Self::in_use`]). `None` while the keychain is locked, or once the
    /// account was removed.
    fn to_keep(&self, used: &Secret) -> Option<Secret> {
        if !self.uses_keychain() || self.is_locked() || self.removed.load(Ordering::SeqCst) {
            return None;
        }
        self.in_use(used)
    }

    /// `used` itself, a password. Signing in here, the refresh token that
    /// came with that access token. `None` once another is in use.
    fn in_use(&self, used: &Secret) -> Option<Secret> {
        if self.signs_in() {
            (self.tokens().1.as_ref())
                .filter(|t| t.access == *used)
                .and_then(|t| t.refresh.clone())
        } else {
            self.secret().clone().filter(|s| s == used)
        }
    }

    /// Keeps the password in the keychain, once the server took it (`used`)
    /// or its account was saved without checking, without waiting for it:
    /// the system may ask to unlock it. A failure is reported, once a try.
    pub fn remember(&self, used: &Secret) {
        {
            // Held for both: a sign-in renewed meanwhile finds it.
            let mut accepted = self.accepted();
            // A login that took long may have used one replaced since.
            if self.in_use(used).is_none() {
                return;
            }
            *accepted = Some(used.clone());
        }
        let Some(secret) = self.to_keep(used) else {
            return;
        };
        {
            let mut held = self.held();
            if held.known.as_ref() == Some(&secret) {
                return;
            }
            held.refused.take_if(|s| *s == secret);
        }
        let (after, saved) = (self.clone(), secret.clone());
        let used = used.clone();
        let wanted = {
            let (creds, used, secret) = (self.clone(), used.clone(), secret.clone());
            move || creds.to_keep(&used).as_ref() == Some(&secret)
        };
        let what = if self.signs_in() {
            "sign-in"
        } else {
            "password"
        };
        keychain::keep(self.keychain_key(), what, secret, wanted, move |result| {
            if result.is_ok() {
                let mut held = after.held();
                // The server may have refused it while it was being kept.
                held.bad = held.refused.as_ref() == Some(&saved);
                held.known = (!held.bad).then(|| saved.clone());
            }
            // If another is in use by now, that one is saved in its turn.
            if let Err(e) = result
                && after.to_keep(&used).as_ref() == Some(&saved)
            {
                // Of now, not of when it was asked for: R pressed since
                // asked for the same save, and it would only fail again.
                after.set_locked_at(after.tries.load(Ordering::SeqCst));
                let name = after.account.shown_name();
                (after.report)(format!("{name}: {e:#} (R tries again)"));
            }
        });
    }

    /// The account is removed: nothing is put in the keychain any more.
    pub fn remove(&self) {
        self.removed.store(true, Ordering::SeqCst);
    }

    pub fn account(&self) -> &Account {
        &self.account
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let secret = Secret::new("hunter2");
        assert!(!format!("{secret:?}").contains("hunter2"));
    }

    /// An account whose password is in the keychain. Tests set none, so using
    /// it fails as one that hasn't opened does.
    fn in_the_keychain() -> Credentials {
        let account = Account {
            email: "me@example.org".into(),
            ..Account::default()
        };
        let creds = Credentials::new(Arc::new(account), true);
        assert!(creds.uses_keychain());
        creds
    }

    #[tokio::test]
    async fn a_locked_keychain_is_left_alone_until_the_user_tries_again() {
        let creds = in_the_keychain();
        let used = async || {
            let ran = Cell::new(false);
            let work = async {
                ran.set(true);
                Err::<(), _>(anyhow!(keychain::Locked("dismissed".into())))
            };
            let result = creds.in_keychain(creds.typed.subscribe(), work).await;
            assert!(result.unwrap_err().is::<keychain::Locked>());
            ran.get()
        };
        assert!(used().await);
        assert!(!used().await, "not asked again");
        assert!(creds.get().await.unwrap_err().is::<keychain::Locked>());
        creds.retry();
        assert!(used().await, "R tries it again");
        creds.set(Secret::new("typed"));
        assert!(used().await, "and so does typing one");
        // In use all the same, and not saved while it's locked.
        let typed = creds.get().await.unwrap();
        assert_eq!(typed.expose(), "typed");
        assert!(creds.to_keep(&typed).is_none());
        // Another failure isn't a locked one.
        creds.retry();
        assert!(creds.to_keep(&typed) == Some(typed));
        let failed = creds.in_keychain(creds.typed.subscribe(), async {
            Err::<(), _>(anyhow!("no such thing"))
        });
        assert!(!failed.await.unwrap_err().is::<keychain::Locked>());
        assert!(!creds.is_locked());
    }

    #[tokio::test]
    async fn after_a_refusal_r_reads_the_keychain_unless_its_own_was_refused() {
        let creds = in_the_keychain();
        let typo = Secret::new("typo");
        creds.set(typo.clone());
        creds.refused(&typo);
        let need = |r: Result<Secret>| r.unwrap_err().is::<NeedPassword>();
        assert!(need(creds.get().await), "asked for, not read");
        assert!(creds.retry(), "it's read now");
        assert!(!creds.retry(), "nothing kept it from being read");
        // Tests have no keychain: reading it fails as a locked one does.
        assert!(!need(creds.get().await), "R reads it");
        // Now the keychain's own.
        let kept = Secret::new("kept");
        creds.set(kept.clone());
        creds.held().known = Some(kept.clone());
        creds.refused(&kept);
        assert!(!creds.retry());
        assert!(need(creds.get().await), "never the refused one again");
        // One the keychain never got says nothing of what it holds.
        creds.held().bad = false;
        creds.refused(&kept);
        assert!(!creds.held().bad && creds.held().refused == Some(kept.clone()));
        // Found there after all: not sent again.
        assert!(!creds.found(&kept) && creds.held().bad && creds.is_refused());
        assert!(creds.found(&Secret::new("other")) && !creds.held().bad);
        // Once the account is removed, a login still out keeps nothing.
        let removed = in_the_keychain();
        removed.set(kept.clone());
        assert!(removed.to_keep(&kept).is_some());
        removed.clone().remove();
        assert!(removed.to_keep(&kept).is_none());
        // Refused again, late, by another connection: a new one stays.
        creds.set(Secret::new("new"));
        creds.refused(&kept);
        // Nor is an old login's, ending late, what R saves.
        creds.remember(&kept);
        assert!(creds.accepted().is_none());
        assert_eq!(creds.get().await.unwrap().expose(), "new");
    }

    #[tokio::test]
    async fn a_password_not_saved_is_said_once_and_saved_when_tried_again() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let creds = in_the_keychain().reporting(move |e| tx.send(e).unwrap());
        creds.set(Secret::new("typed"));
        let used = creds.get().await.unwrap();
        // Tests have no keychain: saving fails, and is said.
        creds.remember(&used);
        assert!(rx.recv().await.unwrap().contains("cannot save"));
        creds.remember(&used);
        assert!(keychain::settle(Duration::from_secs(5)));
        assert!(rx.try_recv().is_err(), "not at every login");
        creds.retry();
        assert!(rx.recv().await.is_some(), "R saves it, with no new login");
        // R again and again while a save is out: it fails once.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let blocked = move || wait.recv().is_err();
        keychain::keep("x".into(), "password", Secret::new("x"), blocked, |_| {});
        for _ in 0..3 {
            creds.retry();
        }
        go.send(()).unwrap();
        assert!(keychain::settle(Duration::from_secs(5)));
        assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
        // What the keychain holds isn't saved again.
        creds.held().known = Some(used);
        creds.retry();
        assert!(keychain::settle(Duration::from_secs(5)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_keychain_that_never_answers_holds_nothing_up() {
        // The system's question to unlock it, left open.
        let open = || std::future::pending::<Result<()>>();
        let creds = in_the_keychain();
        let waited = creds.in_keychain(creds.typed.subscribe(), open()).await;
        assert!(waited.unwrap_err().is::<keychain::Locked>());
        assert!(creds.is_locked());
        // A password typed meanwhile ends the wait, and doesn't wait for it.
        creds.retry();
        let typed = creds.typed.subscribe();
        let (waited, ()) = tokio::join!(creds.in_keychain(typed, open()), async {
            creds.set(Secret::new("typed"))
        });
        assert!(waited.unwrap().is_none());
        assert!(!creds.is_locked(), "it'll be saved");
        // So does R: a wait from before it doesn't undo it.
        let (waited, ()) =
            tokio::join!(creds.in_keychain(creds.typed.subscribe(), open()), async {
                creds.retry();
            });
        assert!(waited.unwrap_err().is::<keychain::Locked>());
        assert!(!creds.is_locked());
        assert_eq!(creds.get().await.unwrap().expose(), "typed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_gives_its_first_line_and_must_succeed() {
        let sh = |script: &str| vec!["/bin/sh".to_string(), "-c".into(), script.into()];
        let secret = run_command(&sh("printf 'pa ss\\nmore\\n'"), false)
            .await
            .unwrap();
        assert_eq!(secret.expose(), "pa ss");
        assert!(run_command(&sh("exit 3"), false).await.is_err());
        assert!(
            run_command(&sh("printf ''"), false).await.is_err(),
            "nothing printed"
        );
        assert!(
            run_command(&sh("head -c 100000 /dev/zero"), false)
                .await
                .is_err(),
            "too much"
        );
        assert!(
            run_command(&["/nonexistent/x".into()], false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn signing_in_gives_its_access_token_until_the_server_refuses_it() {
        let account = Account {
            email: "me@outlook.com".into(),
            host: "outlook.office365.com".into(),
            auth: Auth::Oauth2,
            oauth_client_id: "my-app".into(),
            ..Account::default()
        };
        let creds = Credentials::new(Arc::new(account), false);
        assert!(creds.signs_in());
        let need = |r: Result<Secret>| r.unwrap_err().downcast_ref::<NeedPassword>().is_some();
        assert!(need(creds.get().await), "not signed in yet");
        let tokens = |access: &str| Tokens {
            access: Secret::new(access),
            refresh: Some(Secret::new("rt")),
            renew_at: std::time::Instant::now() + Duration::from_secs(600),
        };
        creds.set_tokens(tokens("at"));
        let used = creds.get().await.unwrap();
        assert_eq!(used.expose(), "at");
        // Renewed before a login took it: not kept yet. After one: what R
        // saves is the renewed one.
        let sign_in = creds.tokens().0;
        creds.renewed(sign_in, tokens("at-1"));
        assert!(creds.accepted().is_none());
        creds.remember(&Secret::new("at-1"));
        let used = creds.renewed(sign_in, tokens("at"));
        assert!(*creds.accepted() == Some(used.clone()));
        // A sign-in while that login was out: the refusal of the old token
        // doesn't throw the new one away.
        creds.set_tokens(tokens("at-2"));
        assert_eq!(creds.renewed(sign_in, tokens("late")).expose(), "at-2");
        creds.refused(&used);
        assert_eq!(creds.get().await.unwrap().expose(), "at-2");
        // Refused: forgotten, and the user signs in again.
        creds.refused(&Secret::new("at-2"));
        assert!(need(creds.get().await));
        creds.retry();
        assert!(need(creds.get().await), "nothing to refresh with");
        // Its refresh token has its own keychain entry, not the password's.
        assert_eq!(creds.keychain_key(), token_key(&creds.id));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_accounts_run_their_command_for_each_login() {
        let account = Account {
            email: "me@example.org".into(),
            auth: Auth::Oauth2,
            password_command: vec!["/bin/echo".into(), "token-1".into()],
            ..Account::default()
        };
        let creds = Credentials::new(Arc::new(account), false);
        let used = creds.get().await.unwrap();
        assert_eq!(used.expose(), "token-1");
        // Refused: not run again until the user asks.
        creds.refused(&used);
        assert!(
            creds
                .get()
                .await
                .unwrap_err()
                .downcast_ref::<NeedPassword>()
                .is_some()
        );
        creds.retry();
        assert_eq!(creds.get().await.unwrap().expose(), "token-1");
        let ask = Account {
            email: "me@example.org".into(),
            password: PasswordFrom::Ask,
            ..Account::default()
        };
        let creds = Credentials::new(Arc::new(ask), false);
        assert!(
            creds
                .get()
                .await
                .unwrap_err()
                .downcast_ref::<NeedPassword>()
                .is_some()
        );
        creds.set(Secret::new("typed"));
        let used = creds.get().await.unwrap();
        assert_eq!(used.expose(), "typed");
        // Typed again while the login with the first was out: kept.
        creds.set(Secret::new("typed again"));
        creds.refused(&used);
        assert_eq!(creds.get().await.unwrap().expose(), "typed again");
        creds.refused(&Secret::new("typed again"));
        assert!(creds.get().await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_password_command_runs_once_and_its_password_is_kept() {
        let runs = std::env::temp_dir().join(format!("tm-runs-{}", std::process::id()));
        let _ = std::fs::remove_file(&runs);
        let script = format!("echo run >> '{}'; echo from-command", runs.display());
        let account = Account {
            email: "me@example.org".into(),
            password: PasswordFrom::Command,
            password_command: vec!["/bin/sh".into(), "-c".into(), script],
            ..Account::default()
        };
        let creds = Credentials::new(Arc::new(account), false);
        // What it printed at start, with the terminal.
        creds.set(Secret::new("at-start"));
        let used = creds.get().await.unwrap();
        assert_eq!(used.expose(), "at-start");
        assert_eq!(creds.get().await.unwrap().expose(), "at-start");
        assert!(!runs.exists(), "not run for each login");
        // Refused: not run again until the user asks, then once.
        creds.refused(&used);
        assert!(creds.get().await.is_err());
        assert!(!runs.exists());
        creds.retry();
        assert_eq!(creds.get().await.unwrap().expose(), "from-command");
        assert_eq!(creds.get().await.unwrap().expose(), "from-command");
        let ran = std::fs::read_to_string(&runs).unwrap();
        let _ = std::fs::remove_file(&runs);
        assert_eq!(ran.lines().count(), 1);
    }
}
