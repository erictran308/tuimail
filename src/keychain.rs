//! The system's keychain. One thread opens it, then reads, saves and
//! deletes in the order asked, however long each takes: the system may ask
//! to unlock it and wait for an answer. So a newer password is never
//! overwritten by an older one that was slow to be saved, nor is one
//! deleted put back. The Secret Service's store waits on a runtime of its
//! own when it's opened, used or dropped, and tokio panics when that's done
//! on a thread already running one (issue #4): nothing else touches it. The
//! thread is never waited for at the end, but for [`finish`].

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::sync::oneshot;

use crate::secrets::Secret;

/// The keychain's name for tuimail's entries.
const SERVICE: &str = "tuimail";
/// How long the keychain may take to open at start, with nothing on the
/// screen yet: a Secret Service that's stuck never answers.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The keychain didn't open within [`OPEN_TIMEOUT`]. It still may: what's
/// asked of it waits for that.
#[derive(Debug)]
pub struct Late;

impl std::fmt::Display for Late {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("it didn't answer")
    }
}

impl std::error::Error for Late {}

/// The keychain can't be used now: it's locked and the user didn't unlock
/// it when the system asked, or it never opened. The password is asked for.
/// (On macOS, dismissing the system's question is another failure: the
/// account is offline until the next check.)
#[derive(Debug)]
pub struct Locked(pub String);

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Locked {}

/// Says `what` failed, keeping a locked keychain apart from other failures.
fn error(what: &str, e: &keyring_core::Error) -> anyhow::Error {
    let said = format!("{what}: {e}");
    match e {
        keyring_core::Error::NoStorageAccess(_) | keyring_core::Error::NoDefaultStore => {
            anyhow!(Locked(said))
        }
        _ => anyhow!(said),
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The keychain's thread, by what it's given to do.
static JOBS: LazyLock<mpsc::Sender<Job>> = LazyLock::new(thread);

/// Starts a thread that does its jobs in order.
fn thread() -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let _ = std::thread::Builder::new()
        .name("keychain".into())
        .spawn(move || rx.into_iter().for_each(|job| job()));
    tx
}

/// Has the keychain's thread do `job`, after all it was given before. One
/// that can't be done (no thread) is dropped, and so is what it answers with.
fn queue(job: impl FnOnce() + Send + 'static) {
    let _ = JOBS.send(Box::new(job));
}

/// Changes asked for and not made yet; each counts until it's dropped.
static CHANGES: AtomicUsize = AtomicUsize::new(0);

struct Change;

impl Change {
    fn new() -> Self {
        CHANGES.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        CHANGES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// tuimail is ending: a change that fails is noted here, since nothing else
/// can say so any more.
static ENDING: AtomicBool = AtomicBool::new(false);
static LOST: AtomicBool = AtomicBool::new(false);

fn note_lost() {
    if ENDING.load(Ordering::SeqCst) {
        LOST.store(true, Ordering::SeqCst);
    }
}

/// From now on nobody shows what's reported: [`finish`] says it.
pub fn ending() {
    ENDING.store(true, Ordering::SeqCst);
}

/// As tuimail ends: waits for the changes asked for, at most `limit`.
/// Whether all were made, those since [`ending`] too.
pub fn finish(limit: Duration) -> bool {
    ending();
    settle(limit) && !LOST.load(Ordering::SeqCst)
}

/// Waits until no change is left to make, at most `limit`.
pub fn settle(limit: Duration) -> bool {
    let start = Instant::now();
    while CHANGES.load(Ordering::SeqCst) > 0 {
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Opens the system's keychain, where entries go from then on. An error
/// says why it can't be used: without one (Linux with no Secret Service),
/// passwords are asked for. [`Late`]: it hasn't opened yet.
pub async fn open() -> Result<()> {
    open_with(&JOBS, keyring_core::set_default_store).await
}

async fn open_with(
    jobs: &mpsc::Sender<Job>,
    with: impl FnOnce(Arc<keyring_core::CredentialStore>) + Send + 'static,
) -> Result<()> {
    let open = move || {
        #[cfg(target_os = "macos")]
        let store = apple_native_keyring_store::keychain::Store::new()?;
        #[cfg(windows)]
        let store = windows_native_keyring_store::Store::new()?;
        #[cfg(all(unix, not(target_os = "macos")))]
        let store = zbus_secret_service_keyring_store::Store::new()?;
        with(store);
        Ok(())
    };
    let (tx, rx) = oneshot::channel();
    let _ = jobs.send(Box::new(move || {
        let _ = tx.send(open());
    }));
    tokio::time::timeout(OPEN_TIMEOUT, rx)
        .await
        .map_err(|_| anyhow!(Late))?
        .context("opening it crashed")?
}

fn read(id: &str) -> Result<Option<Secret>, keyring_core::Error> {
    let password = keyring_core::Entry::new(SERVICE, id).and_then(|entry| entry.get_password());
    match password {
        Ok(password) => Ok(Some(Secret::new(password))),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What the keychain keeps as `id`, or `None`. Not looked up at all if the
/// answer isn't waited for any more once its turn comes.
pub async fn get(id: String) -> Result<Option<Secret>> {
    let (tx, rx) = oneshot::channel();
    queue(move || {
        if !tx.is_closed() {
            let _ = tx.send(read(&id).map_err(|e| error("cannot read the keychain", &e)));
        }
    });
    rx.await.context("cannot use the keychain")?
}

/// Has the keychain keep `secret` as `id`, if it doesn't already and
/// `wanted` still says so when its turn comes; then `done` is told how it
/// went.
pub fn keep(
    id: String,
    what: &'static str,
    secret: Secret,
    wanted: impl Fn() -> bool + Send + 'static,
    done: impl FnOnce(Result<()>) + Send + 'static,
) {
    let change = Change::new();
    queue(move || {
        let _change = change;
        if !wanted() {
            return;
        }
        let kept = match read(&id) {
            Ok(Some(known)) if known == secret => Ok(()),
            // One that isn't text is replaced. After any other failure,
            // saving would only have the system ask once more.
            Err(e) if !matches!(e, keyring_core::Error::BadEncoding(_)) => Err(e),
            // Unlocking it can take a while: asked again.
            _ if !wanted() => return,
            _ => keyring_core::Entry::new(SERVICE, &id)
                .and_then(|entry| entry.set_password(secret.expose())),
        };
        if kept.is_err() {
            note_lost();
        }
        let what = format!("cannot save the {what} in the keychain");
        done(kept.map_err(|e| error(&what, &e)));
    });
}

/// Takes `ids` out of the keychain, up to the first that finds it locked:
/// the system would only ask once more. (On macOS each entry has its own
/// say in who may use it, so all are tried.) `failed` is told an error.
pub fn delete(ids: Vec<String>, failed: impl Fn(anyhow::Error) + Send + 'static) {
    let change = Change::new();
    queue(move || {
        let _change = change;
        for id in ids {
            let deleted =
                keyring_core::Entry::new(SERVICE, &id).and_then(|entry| entry.delete_credential());
            match deleted {
                Ok(()) | Err(keyring_core::Error::NoEntry) => {}
                Err(e) => {
                    let e = error("cannot remove the password from the keychain", &e);
                    let locked = e.is::<Locked>() && !cfg!(target_os = "macos");
                    note_lost();
                    failed(e);
                    if locked {
                        return;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a Secret Service or without one (as in CI), opening it from
    /// inside the runtime must not panic (issue #4). The store isn't set as
    /// the default, so no test can reach the real keychain, and it has a
    /// thread of its own, so one that's stuck holds no other test up.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_opens_from_inside_the_runtime() {
        if let Err(e) = open_with(&thread(), drop).await {
            let crashed = e.is::<oneshot::error::RecvError>();
            assert!(!crashed, "opening the keychain panicked");
        }
    }

    #[tokio::test]
    async fn changes_are_made_in_order_and_failures_told() {
        let (tx, rx) = mpsc::channel();
        let told = |what: &'static str| {
            let tx = tx.clone();
            move |e: anyhow::Error| tx.send((what, e.is::<Locked>())).unwrap()
        };
        let kept = |what: &'static str| {
            let told = told(what);
            move |result: Result<()>| told(result.unwrap_err())
        };
        // Tests open no keychain: each fails as one that never opened does.
        let secret = || Secret::new("x");
        keep("a".into(), "password", secret(), || true, kept("first"));
        keep(
            "a".into(),
            "password",
            secret(),
            || false,
            kept("not wanted any more"),
        );
        delete(vec!["a".into(), "b".into()], told("deleted"));
        assert!(get("a".into()).await.unwrap_err().is::<Locked>());
        let said: Vec<_> = rx.try_iter().collect();
        assert_eq!(said[..2], [("first", true), ("deleted", true)]);
        let deletes = if cfg!(target_os = "macos") { 2 } else { 1 };
        assert_eq!(said.len(), 1 + deletes, "up to one that's locked");
        assert!(settle(Duration::from_secs(5)), "nothing left to do");
    }
}
