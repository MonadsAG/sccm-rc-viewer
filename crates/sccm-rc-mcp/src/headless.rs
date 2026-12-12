//! Headless backend: the MCP server runs its own windowless SCCM RC session.
//!
//! The session (connect, RDP, active loop, graceful disconnect) runs on its
//! own thread with a current-thread runtime, as in the viewer. A sink copies
//! every graphics update into a shared RGBA frame and feeds a `FrameWatch`;
//! input goes through the session's input channel. Dropping the input sender
//! ends the active session, after which the thread disconnects so the till is
//! released.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use sccm_rc_core::agent::exec::{
    self, bad_args, no_image, ok, session_err, Chunk, Held, DEFAULT_MAX_WIDTH, STEP_GAP,
};
use sccm_rc_core::agent::proto::{Command, ErrorCode, Reply};
use sccm_rc_core::agent::shot::{self, ShotError, ShotSpace};
use sccm_rc_core::agent::wait::FrameWatch;
use sccm_rc_core::frame::{Copied, FrameCopier};
use sccm_rc_core::rdp::{
    self, FastPathInputEvent, FrameView, InputReceiver, InputSender, RdpOptions, SessionSink,
    UpdateRegion,
};
use sccm_rc_core::{audit, Error as CoreError, LogonCredentials, SccmSession};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::backend::Backend;
use crate::creds;

/// No tool call for this long → graceful disconnect.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long to wait for the session thread to confirm the disconnect.
const RELEASE_WAIT: Duration = Duration::from_secs(3);
/// How long `connect` waits for the first desktop image.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(10);
/// Bound on SCCM logon + RDP negotiation.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
/// How long connect waits for the Keychain. Reading the viewer's item can
/// show a macOS access dialog (first use, or after an update); when nobody
/// is at the Mac, connect gives up instead of hanging. The dialog stays
/// open: once someone clicks Always Allow, later connects need nobody.
const KEYCHAIN_WAIT: Duration = Duration::from_secs(30);
/// A Keychain lookup (maybe an open access dialog) is still running; a
/// second one would only stack another dialog.
static KEYCHAIN_PENDING: AtomicBool = AtomicBool::new(false);
const POLL: Duration = Duration::from_millis(50);
/// Requested desktop size; the shadowed till reports its own.
const DESK_W: u16 = 1920;
const DESK_H: u16 = 1080;

const MSG_EXISTING_SESSION: &str = "another remote-control session is active, e.g. your viewer or a session that was not released; try again later";
const MSG_IN_USE: &str = "the till is in use by a logged-on user; use force to take it over";

/// Latest desktop image (RGBA8). `w == 0` until the first update.
#[derive(Default)]
pub struct Frame {
    pub rgba: Vec<u8>,
    pub w: u16,
    pub h: u16,
}

/// State shared between the session thread and the backend.
#[derive(Default)]
pub struct Shared {
    pub frame: Mutex<Frame>,
    pub watch: Mutex<FrameWatch>,
    /// Why the session ended; set once.
    pub ended: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn end(&self, reason: impl Into<String>) {
        let mut e = lock(&self.ended);
        if e.is_none() {
            *e = Some(reason.into());
        }
    }

    fn ended(&self) -> Option<String> {
        lock(&self.ended).clone()
    }

    fn desk_size(&self) -> (u16, u16) {
        let f = lock(&self.frame);
        (f.w, f.h)
    }
}

/// Copies graphics updates into `Shared`: the dirty region, and the whole
/// image every 300 ms like the viewer (see `sccm_rc_core::frame`).
struct Sink {
    shared: Arc<Shared>,
    copier: FrameCopier,
}

impl SessionSink for Sink {
    fn on_graphics_update(&mut self, frame: &dyn FrameView, r: UpdateRegion) {
        let (w, h, data) = (frame.width(), frame.height(), frame.data());
        let now = Instant::now();
        {
            let mut f = lock(&self.shared.frame);
            let dst = (u32::from(f.w), u32::from(f.h));
            let src = (u32::from(w), u32::from(h));
            if self.copier.copy(&mut f.rgba, dst, data, src, r, now) == Copied::Full {
                f.w = w;
                f.h = h;
            }
        }
        lock(&self.shared.watch).on_update(now);
    }

    fn on_terminate(&mut self, reason: String) {
        info!(%reason, "session terminated by the till");
        self.shared
            .end(format!("the till ended the session: {reason}"));
    }
}

/// A running session as the backend sees it.
pub struct Session {
    input: Arc<Mutex<Option<InputSender>>>,
    /// Keys and buttons that sent input left pressed (a cancelled command);
    /// released before the session is stopped.
    held: Arc<Mutex<Held>>,
    shared: Arc<Shared>,
    done: Option<oneshot::Receiver<()>>,
    view_only: bool,
    /// A logged-on user was reported and taken over (force).
    took_over: bool,
    /// The credentials this session logged on with: `status` reports the
    /// account, and `secret_ref` ("logon") types the password from here
    /// (no Keychain access at typing time). Wiped on drop.
    pub logon: Option<LogonCredentials>,
}

/// A session that is still starting, or was abandoned while starting. It is
/// registered before any start-up await, so shutdown and the next connect
/// can stop it and wait for the till to be released.
pub struct Pending {
    input: Arc<Mutex<Option<InputSender>>>,
    done: Option<oneshot::Receiver<()>>,
}

pub type PendingSlot = Arc<Mutex<Option<Pending>>>;

impl Session {
    pub fn new(
        input: InputSender,
        shared: Arc<Shared>,
        done: Option<oneshot::Receiver<()>>,
        view_only: bool,
    ) -> Self {
        Self {
            input: Arc::new(Mutex::new(Some(input))),
            held: Arc::default(),
            shared,
            done,
            view_only,
            took_over: false,
            logon: None,
        }
    }

    /// A session whose thread signals `done` once the till is released.
    /// Registers it in `slot` first: if the start-up is cancelled or times
    /// out, the backend can still stop it and wait for the release.
    pub fn start(
        input: InputSender,
        shared: Arc<Shared>,
        done: oneshot::Receiver<()>,
        slot: &PendingSlot,
    ) -> Self {
        let s = Self::new(input, shared, None, false);
        *lock(slot) = Some(Pending {
            input: s.input.clone(),
            done: Some(done),
        });
        s
    }

    /// Ask the session to end: let go of held keys and buttons, then close
    /// the input channel, which ends the active session; the session thread
    /// then disconnects.
    fn stop(&self) {
        release_and_close(&self.input, &self.held);
    }

    fn stopped(&self) -> bool {
        lock(&self.input).is_none()
    }

    /// Stop and wait up to 3 s for the till to be released. `false` if the
    /// release was not confirmed in time.
    async fn stop_and_wait(&mut self) -> bool {
        self.stop();
        match self.done.take() {
            Some(d) => tokio::time::timeout(RELEASE_WAIT, d).await.is_ok(),
            None => true,
        }
    }

    fn ended(&self) -> Option<String> {
        self.shared.ended().or_else(|| {
            self.stopped()
                .then(|| "the session was stopped".to_string())
        })
    }

    fn has_frame(&self) -> bool {
        self.shared.desk_size().0 > 0
    }

    async fn send(&self, events: Vec<FastPathInputEvent>) -> Result<(), Reply> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = lock(&self.input).clone();
        let Some(tx) = tx else {
            return Err(session_ended());
        };
        // Tracked before the await: if the call is cancelled, a press that
        // may have been queued is still released on stop (releasing a key
        // that never went down is harmless).
        lock(&self.held).track(&events);
        tx.send(events).await.map_err(|_| session_ended())
    }
}

/// Close a session's input channel. Whatever is still held is released first
/// (queued ahead of the close), so nothing stays pressed on the till.
fn release_and_close(input: &Mutex<Option<InputSender>>, held: &Mutex<Held>) -> bool {
    let Some(tx) = lock(input).take() else {
        return false;
    };
    let release = lock(held).release_all();
    if !release.is_empty() && tx.try_send(release).is_err() {
        warn!("could not queue the release of held keys/buttons");
    }
    true
}

pub type ConnectFuture = Pin<Box<dyn Future<Output = Result<Session, Reply>> + Send>>;
type Connector = Box<dyn FnMut(String, bool, PendingSlot) -> ConnectFuture + Send>;
type Audit = Arc<dyn Fn(&str, &str) + Send + Sync>;

struct Conn {
    target: String,
    session: Session,
    shot: Option<ShotSpace>,
    watchdog: tokio::task::JoinHandle<()>,
}

pub struct Headless {
    connector: Connector,
    audit: Audit,
    idle: Duration,
    last_call: Arc<Mutex<Instant>>,
    conn: Option<Conn>,
    pending: PendingSlot,
    release_wait: Duration,
}

impl Headless {
    /// The real backend: credentials from env / last user / Keychain.
    pub fn new() -> Self {
        // An explicit logon the till rejected is never retried in this
        // process: every retry is another failed logon (lockout).
        let rejected: Arc<Mutex<Option<String>>> = Arc::default();
        Self::with_connector(move |target, force, slot| {
            let rejected = rejected.clone();
            Box::pin(async move { real_connect(target, force, rejected, slot).await })
        })
    }

    pub fn with_connector(
        connector: impl FnMut(String, bool, PendingSlot) -> ConnectFuture + Send + 'static,
    ) -> Self {
        Self {
            connector: Box::new(connector),
            audit: Arc::new(|t: &str, a: &str| audit::log_agent(t, a)),
            idle: IDLE_TIMEOUT,
            last_call: Arc::new(Mutex::new(Instant::now())),
            conn: None,
            pending: PendingSlot::default(),
            release_wait: RELEASE_WAIT,
        }
    }

    #[cfg(test)]
    fn with_release_wait(mut self, d: Duration) -> Self {
        self.release_wait = d;
        self
    }

    /// Stop a pending (starting or abandoned) session and wait for its
    /// release. `false` if it is still winding down; it stays registered.
    async fn reap_pending(&mut self) -> bool {
        let p = lock(&self.pending).take();
        let Some(mut p) = p else {
            return true;
        };
        lock(&p.input).take();
        let released = match p.done.as_mut() {
            Some(d) => tokio::time::timeout(self.release_wait, d).await.is_ok(),
            None => true,
        };
        if !released {
            warn!("an abandoned connection attempt has not released the till yet");
            *lock(&self.pending) = Some(p);
        }
        released
    }

    #[cfg(test)]
    fn with_audit(mut self, f: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        self.audit = Arc::new(f);
        self
    }

    #[cfg(test)]
    fn with_idle(mut self, idle: Duration) -> Self {
        self.idle = idle;
        self
    }

    fn touch(&self) {
        *lock(&self.last_call) = Instant::now();
    }

    fn idle_s(&self) -> u64 {
        lock(&self.last_call).elapsed().as_secs()
    }

    fn audit(&self, action: &str) {
        if let Some(c) = &self.conn {
            (self.audit)(&c.target, action);
        }
    }

    /// Drop a session that ended on its own; returns why.
    async fn reap(&mut self) -> Option<String> {
        let reason = self.conn.as_ref()?.session.ended()?;
        let mut c = self.conn.take()?;
        c.watchdog.abort();
        c.session.stop_and_wait().await;
        Some(reason)
    }

    async fn close(&mut self, why: &str) -> Option<(String, bool)> {
        let mut c = self.conn.take()?;
        c.watchdog.abort();
        (self.audit)(&c.target, why);
        let released = c.session.stop_and_wait().await;
        if !released {
            warn!(target = %c.target, "till release not confirmed within 3 s");
        }
        Some((c.target, released))
    }

    fn spawn_watchdog(&self, target: String, session: &Session) -> tokio::task::JoinHandle<()> {
        let (idle, last) = (self.idle, self.last_call.clone());
        let (input, held, shared, audit) = (
            session.input.clone(),
            session.held.clone(),
            session.shared.clone(),
            self.audit.clone(),
        );
        tokio::spawn(async move {
            loop {
                let since = lock(&last).elapsed();
                if since >= idle {
                    if release_and_close(&input, &held) {
                        let mins = idle.as_secs() / 60;
                        warn!(%target, "idle timeout: disconnecting");
                        shared.end(format!("disconnected after {mins} min without a tool call"));
                        audit(&target, "disconnect (idle timeout)");
                    }
                    return;
                }
                tokio::time::sleep(idle - since).await;
            }
        })
    }

    fn desk_size(&self) -> (u16, u16) {
        self.conn
            .as_ref()
            .map(|c| c.session.shared.desk_size())
            .unwrap_or((0, 0))
    }

    /// Map a point from the tool's coordinate space to desktop pixels.
    fn map_point(&self, x: f64, y: f64, relative: bool) -> Result<(u16, u16), Reply> {
        let (w, h) = self.desk_size();
        let shot = self.conn.as_ref().and_then(|c| c.shot);
        exec::map_point(x, y, relative, shot.as_ref(), w, h)
    }

    fn view_only(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.session.view_only)
    }

    fn session(&self) -> Result<&Session, Reply> {
        self.conn
            .as_ref()
            .map(|c| &c.session)
            .ok_or_else(not_connected)
    }

    async fn step(&mut self, cmd: Command, idle_s: u64) -> Reply {
        match self.step_inner(cmd, idle_s).await {
            Ok(r) | Err(r) => r,
        }
    }

    async fn step_inner(&mut self, cmd: Command, idle_s: u64) -> Result<Reply, Reply> {
        match cmd {
            Command::Status => Ok(match &self.conn {
                Some(c) => {
                    let (w, h) = c.session.shared.desk_size();
                    Reply::Status {
                        connected: true,
                        target: Some(c.target.clone()),
                        desk_w: w,
                        desk_h: h,
                        mode: "headless".into(),
                        idle_s,
                        user: c.session.logon.as_ref().map(LogonCredentials::display_name),
                    }
                }
                None => Reply::Status {
                    connected: false,
                    target: None,
                    desk_w: 0,
                    desk_h: 0,
                    mode: "headless".into(),
                    idle_s,
                    user: None,
                },
            }),
            Command::Disconnect => Ok(ok(match self.close("disconnect").await {
                Some((t, true)) => format!("disconnected from {t}"),
                Some((t, false)) => format!(
                    "disconnected from {t} (release not confirmed within 3 s; the till may report an existing session for a while)"
                ),
                None => "not connected".into(),
            })),
            Command::Screenshot { region, max_width } => {
                self.session()?;
                let (rgba, w, h) = {
                    let shared = self.session()?.shared.clone();
                    let f = lock(&shared.frame);
                    if f.w == 0 {
                        return Err(no_image());
                    }
                    (f.rgba.clone(), f.w, f.h)
                };
                let mw = max_width.unwrap_or(DEFAULT_MAX_WIDTH);
                self.audit(&exec::screenshot_audit(region));
                let (png, space) =
                    tokio::task::spawn_blocking(move || shot::take(&rgba, w, h, region, mw))
                        .await
                        .map_err(|e| session_err(format!("screenshot failed: {e}")))?
                        .map_err(|e| match e {
                            ShotError::BadRegion => bad_args(e.to_string()),
                            e => session_err(format!("screenshot failed: {e}")),
                        })?;
                if let Some(c) = self.conn.as_mut() {
                    c.shot = Some(space);
                }
                Ok(Reply::Image {
                    png_base64: base64::engine::general_purpose::STANDARD.encode(png),
                    desk_w: w,
                    desk_h: h,
                    scale: space.scale(),
                })
            }
            cmd @ (Command::Click { .. }
            | Command::Move { .. }
            | Command::Scroll { .. }
            | Command::TypeText { .. }
            | Command::Key { .. }) => {
                if self.session()?.view_only {
                    return Err(exec::view_only());
                }
                let plan = exec::plan_input(&cmd, |x, y, r| self.map_point(x, y, r))?
                    .ok_or_else(|| bad_args("not an input command"))?;
                drop(cmd);
                self.audit(&plan.audit);
                let s = self.session()?;
                for chunk in plan.chunks {
                    match chunk {
                        Chunk::Input(ev) => s.send(ev).await?,
                        Chunk::Pause(d) => tokio::time::sleep(d).await,
                        Chunk::Yield => {}
                    }
                }
                Ok(ok(plan.done))
            }
            // Replaced by run() before it gets here.
            Command::TypeLogonPassword => Err(bad_args("no logon password to type")),
            // Replaced by the MCP server (mcp.rs) before any backend sees it.
            Command::TypeStoredPassword { .. } => Err(bad_args("no stored password to type")),
            Command::Wait {
                change,
                stable_ms,
                timeout_ms,
            } => {
                let shared = self.session()?.shared.clone();
                exec::check_wait(timeout_ms)?;
                let mark = lock(&shared.watch).mark();
                let started = Instant::now();
                let timeout = Duration::from_millis(timeout_ms);
                loop {
                    let r = lock(&shared.watch).evaluate(
                        mark,
                        change,
                        stable_ms,
                        started,
                        timeout,
                        Instant::now(),
                    );
                    if let Some(r) = r {
                        return Ok(exec::wait_reply(r));
                    }
                    if self.session()?.ended().is_some() {
                        return Err(session_ended());
                    }
                    self.touch();
                    tokio::time::sleep(POLL).await;
                }
            }
            Command::Batch { .. } => Err(bad_args("batch steps cannot contain another batch")),
        }
    }
}

impl Default for Headless {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Backend for Headless {
    fn mode(&self) -> Option<crate::backend::ConnectMode> {
        Some(crate::backend::ConnectMode::Headless)
    }

    async fn connect(&mut self, target: &str, force: bool) -> Reply {
        self.touch();
        self.reap().await;
        if let Some(c) = &self.conn {
            return bad_args(format!("already connected to {}", c.target));
        }
        let target = target.trim().to_string();
        if target.is_empty() {
            return bad_args("connect needs a non-empty target");
        }
        // An earlier attempt that was cancelled or timed out may still hold
        // the till: stop it and wait for the release before starting anew.
        if !self.reap_pending().await {
            return session_err(
                "the previous connection attempt has not released the till yet; try again in a few seconds",
            );
        }
        (self.audit)(
            &target,
            if force {
                "connect (force: take over a logged-on user)"
            } else {
                "connect"
            },
        );
        let mut session = match (self.connector)(target.clone(), force, self.pending.clone()).await
        {
            Ok(s) => s,
            Err(reply) => {
                if let Reply::Error { message, .. } = &reply {
                    (self.audit)(&target, &format!("connect failed: {message}"));
                }
                self.reap_pending().await;
                return reply;
            }
        };
        // Established: the session now owns its release signal.
        if let Some(p) = lock(&self.pending).take() {
            if session.done.is_none() {
                session.done = p.done;
            }
        }
        self.touch();
        let mut text = format!("connected to {target}");
        if session.took_over {
            (self.audit)(&target, "take-over of a logged-on user");
            text.push_str("; took the till over from the logged-on user");
        } else if force {
            text.push_str(" with force (no logged-on user was reported)");
        }
        if session.view_only {
            text.push_str("; view only: the till grants no control, input commands are refused");
        }
        if !session.has_frame() {
            text.push_str("; no desktop image yet, use wait before screenshot");
        }
        let watchdog = self.spawn_watchdog(target.clone(), &session);
        self.conn = Some(Conn {
            target,
            session,
            shot: None,
            watchdog,
        });
        ok(text)
    }

    async fn run(&mut self, cmd: Command) -> Reply {
        if let Err(e) = exec::check(&cmd) {
            return e;
        }
        let idle_s = self.idle_s();
        self.touch();
        let reaped = self.reap().await;
        // secret_ref: type the password this session logged on with.
        let cmd = match &self.conn {
            Some(c) if exec::uses_logon_password(&cmd) => {
                match exec::resolve_logon_password(cmd, c.session.logon.as_ref()) {
                    Ok(cmd) => cmd,
                    Err(e) => return e,
                }
            }
            _ => cmd,
        };
        let r = match cmd {
            Command::Status | Command::Disconnect => self.step(cmd, idle_s).await,
            _ if self.conn.is_none() => match reaped {
                Some(why) => Reply::Error {
                    code: ErrorCode::NotConnected,
                    message: format!("session ended ({why}); connect again"),
                    completed_steps: None,
                },
                None => not_connected(),
            },
            // As in live mode: no input at all, and no batch (it may hold any).
            ref c if exec::sends_input(c) && self.view_only() => exec::view_only(),
            Command::Batch { steps } => {
                let n = steps.len();
                let mut notes = Vec::new();
                for (i, s) in steps.into_iter().enumerate() {
                    if i > 0 {
                        tokio::time::sleep(STEP_GAP).await;
                    }
                    self.touch();
                    match self.step(s, idle_s).await {
                        e @ Reply::Error { .. } => {
                            self.touch();
                            return exec::step_failed(i, e);
                        }
                        Reply::Ok { text } => notes.push(text),
                        _ => {}
                    }
                }
                exec::batch_done(n, &notes)
            }
            cmd => self.step(cmd, idle_s).await,
        };
        self.touch();
        r
    }

    async fn shutdown(&mut self) {
        if let Some((t, released)) = self.close("disconnect (shutdown)").await {
            info!(target = %t, released, "disconnected on shutdown");
        }
        // A connect that was still starting (e.g. cancelled by a signal).
        if !self.reap_pending().await {
            warn!("shutdown: a starting session did not confirm the release in time");
        }
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> Reply {
    exec::err(code, message)
}

fn not_connected() -> Reply {
    err(ErrorCode::NotConnected, "not connected; call connect first")
}

fn session_ended() -> Reply {
    err(
        ErrorCode::NotConnected,
        "the session has ended; connect again",
    )
}

/// A failed start: the reply, and whether the till rejected the logon.
struct StartError {
    reply: Reply,
    logon_rejected: bool,
}

fn map_connect_error(target: &str, user: &str, e: &CoreError) -> StartError {
    match e {
        CoreError::ExistingSession => StartError {
            reply: err(ErrorCode::ExistingSession, MSG_EXISTING_SESSION),
            logon_rejected: false,
        },
        CoreError::LogonRejected(_) | CoreError::Sspi(_) => StartError {
            reply: session_err(format!(
                "logon as {user} failed: {e}. Not retried (account lockout risk): fix the password (viewer Keychain or SCCM_PASS) and restart the MCP server"
            )),
            logon_rejected: true,
        },
        e => StartError {
            reply: session_err(format!("connecting to {target} failed: {e}")),
            logon_rejected: false,
        },
    }
}

/// Wait for the first desktop image. A "host in use" report before it means a
/// logged-on user; without force the session is stopped and released.
pub(crate) async fn await_first_frame(
    mut session: Session,
    host_in_use: &AtomicBool,
    force: bool,
    timeout: Duration,
) -> Result<Session, Reply> {
    let deadline = Instant::now() + timeout;
    loop {
        let in_use = host_in_use.load(Ordering::SeqCst);
        if !force && in_use {
            // The caller waits for the release (pending slot or `done`).
            session.stop_and_wait().await;
            return Err(err(ErrorCode::InUse, MSG_IN_USE));
        }
        if session.has_frame() {
            session.took_over = force && in_use;
            return Ok(session);
        }
        if let Some(why) = session.shared.ended() {
            session.stop_and_wait().await;
            return Err(session_err(format!(
                "the session ended before the first image: {why}"
            )));
        }
        if Instant::now() >= deadline {
            // Connected, just slow to paint; connect says so.
            session.took_over = force && in_use;
            return Ok(session);
        }
        tokio::time::sleep(POLL).await;
    }
}

const KEYCHAIN_ASKING: &str = "macOS is asking on the Mac whether sccm-rc-mcp may read the saved logon password, and nobody has answered. Once someone clicks Always Allow in that dialog, connect works without anyone at the Mac.";

async fn real_connect(
    target: String,
    force: bool,
    rejected: Arc<Mutex<Option<String>>>,
    slot: PendingSlot,
) -> Result<Session, Reply> {
    if let Some(user) = lock(&rejected).clone() {
        return Err(session_err(format!(
            "an earlier logon as {user} was rejected; not retrying (account lockout risk). Fix the password and restart the MCP server"
        )));
    }
    // The Keychain lookup can block on a system dialog; see KEYCHAIN_WAIT.
    if KEYCHAIN_PENDING.swap(true, Ordering::SeqCst) {
        return Err(session_err(KEYCHAIN_ASKING));
    }
    let lookup = tokio::task::spawn_blocking(|| {
        let r = creds::resolve(
            |k| std::env::var(k).ok(),
            creds::last_user(),
            sccm_rc_core::keychain::load_checked,
        );
        KEYCHAIN_PENDING.store(false, Ordering::SeqCst);
        r
    });
    let creds = tokio::time::timeout(KEYCHAIN_WAIT, lookup)
        .await
        .map_err(|_| session_err(KEYCHAIN_ASKING))?
        .map_err(|e| session_err(format!("credential lookup failed: {e}")))?
        .map_err(|e| session_err(e.to_string()))?;
    let user = creds.display_name();
    let logon = creds.clone();

    let shared = Arc::new(Shared::default());
    let opts = RdpOptions {
        takeover: force,
        host_in_use: Arc::new(AtomicBool::new(false)),
    };
    let host_in_use = opts.host_in_use.clone();
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(256);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<bool, StartError>>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let thread_shared = shared.clone();
    let thread_target = target.clone();
    std::thread::Builder::new()
        .name("sccm-rc-session".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(session_thread(
                    thread_target,
                    creds,
                    opts,
                    thread_shared,
                    input_rx,
                    ready_tx,
                )),
                Err(e) => {
                    let _ = ready_tx.send(Err(StartError {
                        reply: session_err(format!("runtime: {e}")),
                        logon_rejected: false,
                    }));
                }
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| session_err(format!("could not start the session thread: {e}")))?;
    // Registered before the start-up await: if this future is dropped (signal)
    // or times out, shutdown / the next connect stop it and wait for release.
    let mut session = Session::start(input_tx, shared, done_rx, &slot);
    session.logon = Some(logon);

    session.view_only = match tokio::time::timeout(STARTUP_TIMEOUT, ready_rx).await {
        Ok(Ok(Ok(view_only))) => view_only,
        Ok(Ok(Err(e))) => {
            if e.logon_rejected {
                *lock(&rejected) = Some(user);
            }
            return Err(e.reply);
        }
        Ok(Err(_)) => return Err(session_err("the session thread stopped unexpectedly")),
        Err(_) => {
            // Closing input lets the thread wind down and disconnect; the
            // backend reaps it through the pending slot.
            session.stop();
            return Err(session_err(format!(
                "connecting to {target} timed out after {} s",
                STARTUP_TIMEOUT.as_secs()
            )));
        }
    };
    await_first_frame(session, &host_in_use, force, FIRST_FRAME_WAIT).await
}

/// Runs on the session thread. Reports start-up via `ready` (Ok(view_only)),
/// then runs until the input channel closes or the till ends the session,
/// and always disconnects once the SCCM session exists.
async fn session_thread(
    target: String,
    creds: LogonCredentials,
    opts: RdpOptions,
    shared: Arc<Shared>,
    mut input_rx: InputReceiver,
    ready: oneshot::Sender<Result<bool, StartError>>,
) {
    let user = creds.display_name();
    // Core limitation: on this timeout the half-built SCCM session future is
    // dropped without a disconnect (there is no session to disconnect yet);
    // if the till had already granted it, it may report an existing session
    // until the server times it out.
    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        SccmSession::connect_with(&target, Some(&creds)),
    )
    .await;
    drop(creds);
    let mut session = match connected {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            warn!(error = %e, "SCCM connect failed");
            shared.end(e.to_string());
            let _ = ready.send(Err(map_connect_error(&target, &user, &e)));
            return;
        }
        Err(_) => {
            shared.end("connect timed out");
            let _ = ready.send(Err(StartError {
                reply: session_err(format!(
                    "connecting to {target} timed out after {} s",
                    CONNECT_TIMEOUT.as_secs()
                )),
                logon_rejected: false,
            }));
            return;
        }
    };
    let grant = session.grant();
    let grant_s = format!("{grant:?}");
    info!(grant = %grant_s, "session established");
    audit::log_event(&target, &grant_s, "connect", None);
    let started = Instant::now();
    let counter = Arc::new(AtomicU64::new(0));
    let mut ready = Some(ready);
    let res = async {
        // Bounded, so an abandoned start-up always reaches disconnect().
        let (result, buf, share_id) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            rdp::connect_rdp_with(&mut session, DESK_W, DESK_H, &[], counter.clone(), &opts),
        )
        .await
        .map_err(|_| CoreError::Protocol("RDP negotiation timed out".into()))??;
        info!("RDP active");
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(grant == sccm_rc_core::Grant::ViewOnly));
        }
        let mut sink = Sink {
            shared: shared.clone(),
            copier: FrameCopier::new(),
        };
        rdp::run_active_session_with(
            &mut session,
            result,
            buf,
            share_id,
            &mut sink,
            &mut input_rx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            counter,
            &opts,
        )
        .await
    }
    .await;
    session.disconnect().await;
    audit::log_event(
        &target,
        &grant_s,
        "disconnect",
        Some(started.elapsed().as_secs()),
    );
    match &res {
        Ok(()) => shared.end("the session was closed"),
        Err(e) => {
            warn!(error = %e, "session error");
            shared.end(format!("session error: {e}"));
        }
    }
    if let Some(r) = ready.take() {
        let msg = match res {
            Err(e) => format!("setting up the display failed: {e}"),
            Ok(()) => "setting up the display failed".into(),
        };
        let _ = r.send(Err(StartError {
            reply: session_err(msg),
            logon_rejected: false,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sccm_rc_core::agent::proto::Button;
    use sccm_rc_core::rdp::PointerFlags;
    use std::sync::atomic::AtomicUsize;

    type Audited = Arc<Mutex<Vec<String>>>;

    /// A stub session with a `w`x`h` frame (0 = no frame yet).
    fn stub(w: u16, h: u16) -> (Session, InputReceiver, Arc<Shared>) {
        let shared = Arc::new(Shared::default());
        if w > 0 {
            let mut f = lock(&shared.frame);
            f.rgba = vec![0x80; w as usize * h as usize * 4];
            f.w = w;
            f.h = h;
        }
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        (Session::new(tx, shared.clone(), None, false), rx, shared)
    }

    /// A backend whose connector hands out stub sessions; the receivers
    /// are kept so the sessions stay alive.
    fn backend(
        w: u16,
        h: u16,
    ) -> (
        Headless,
        Arc<Mutex<Vec<InputReceiver>>>,
        Audited,
        Arc<AtomicUsize>,
    ) {
        let rxs: Arc<Mutex<Vec<InputReceiver>>> = Arc::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let audited: Audited = Arc::default();
        let (r2, c2, a2) = (rxs.clone(), calls.clone(), audited.clone());
        let hl = Headless::with_connector(move |_t, _f, _slot| {
            c2.fetch_add(1, Ordering::SeqCst);
            let (s, rx, _) = stub(w, h);
            lock(&r2).push(rx);
            Box::pin(async move { Ok(s) })
        })
        .with_audit(move |t, a| lock(&a2).push(format!("{t}: {a}")));
        (hl, rxs, audited, calls)
    }

    fn drain(rxs: &Arc<Mutex<Vec<InputReceiver>>>) -> Vec<FastPathInputEvent> {
        let mut out = Vec::new();
        for rx in lock(rxs).iter_mut() {
            while let Ok(v) = rx.try_recv() {
                out.extend(v);
            }
        }
        out
    }

    fn mouse_pos(ev: &[FastPathInputEvent]) -> Vec<(PointerFlags, u16, u16)> {
        ev.iter()
            .filter_map(|e| match e {
                FastPathInputEvent::MouseEvent(m) => Some((m.flags, m.x_position, m.y_position)),
                _ => None,
            })
            .collect()
    }

    fn is_ok(r: &Reply) -> bool {
        matches!(r, Reply::Ok { .. })
    }

    fn code(r: &Reply) -> Option<ErrorCode> {
        match r {
            Reply::Error { code, .. } => Some(*code),
            _ => None,
        }
    }

    fn click(x: f64, y: f64, relative: bool) -> Command {
        Command::Click {
            x,
            y,
            relative,
            button: Button::Left,
            double: false,
        }
    }

    #[tokio::test]
    async fn second_connect_rejected() {
        let (mut hl, _rx, _a, calls) = backend(100, 100);
        assert!(is_ok(&hl.connect("till-a", false).await));
        let r = hl.connect("till-b", false).await;
        assert_eq!(
            r,
            Reply::Error {
                code: ErrorCode::BadArgs,
                message: "already connected to till-a".into(),
                completed_steps: None
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // After a disconnect a new connect works.
        assert!(is_ok(&hl.run(Command::Disconnect).await));
        assert!(is_ok(&hl.connect("till-b", false).await));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn commands_need_a_connection() {
        let (mut hl, _rx, _a, _c) = backend(100, 100);
        assert_eq!(
            code(&hl.run(click(1.0, 1.0, false)).await),
            Some(ErrorCode::NotConnected)
        );
        match hl.run(Command::Status).await {
            Reply::Status {
                connected, mode, ..
            } => {
                assert!(!connected);
                assert_eq!(mode, "headless");
            }
            r => panic!("{r:?}"),
        }
    }

    #[tokio::test]
    async fn click_before_screenshot_uses_desktop_pixels() {
        let (mut hl, rxs, _a, _c) = backend(1920, 1080);
        hl.connect("t", false).await;
        assert!(is_ok(&hl.run(click(960.0, 540.0, false)).await));
        let m = mouse_pos(&drain(&rxs));
        assert_eq!(
            m,
            vec![
                (PointerFlags::MOVE, 960, 540),
                (PointerFlags::LEFT_BUTTON | PointerFlags::DOWN, 960, 540),
                (PointerFlags::LEFT_BUTTON, 960, 540),
            ]
        );
        assert_eq!(
            code(&hl.run(click(1920.0, 10.0, false)).await),
            Some(ErrorCode::BadArgs)
        );
    }

    #[tokio::test]
    async fn click_maps_through_screenshot_space() {
        let (mut hl, rxs, _a, _c) = backend(1920, 1080);
        hl.connect("t", false).await;
        match hl
            .run(Command::Screenshot {
                region: None,
                max_width: None,
            })
            .await
        {
            Reply::Image {
                desk_w,
                desk_h,
                scale,
                png_base64,
            } => {
                assert_eq!((desk_w, desk_h), (1920, 1080));
                assert!((scale - 1.5).abs() < 1e-9);
                assert!(!png_base64.is_empty());
            }
            r => panic!("{r:?}"),
        }
        assert!(is_ok(&hl.run(click(640.0, 360.0, false)).await));
        assert_eq!(mouse_pos(&drain(&rxs))[0], (PointerFlags::MOVE, 960, 540));
        // Relative ignores the screenshot space.
        assert!(is_ok(
            &hl.run(Command::Move {
                x: 1.0,
                y: 1.0,
                relative: true
            })
            .await
        ));
        assert_eq!(
            mouse_pos(&drain(&rxs)),
            vec![(PointerFlags::MOVE, 1919, 1079)]
        );
        // Outside the 1280x720 image.
        assert_eq!(
            code(&hl.run(click(1281.0, 10.0, false)).await),
            Some(ErrorCode::BadArgs)
        );
    }

    #[tokio::test]
    async fn stale_screenshot_rejected_after_resize() {
        let (s, _rx, shared) = stub(1920, 1080);
        let slot = Arc::new(Mutex::new(Some(s)));
        let mut hl = Headless::with_connector(move |_t, _f, _slot| {
            let s = lock(&slot).take().unwrap();
            Box::pin(async move { Ok(s) })
        })
        .with_audit(|_, _| {});
        hl.connect("t", false).await;
        hl.run(Command::Screenshot {
            region: None,
            max_width: None,
        })
        .await;
        {
            let mut f = lock(&shared.frame);
            f.w = 1024;
            f.h = 768;
            f.rgba = vec![0; 1024 * 768 * 4];
        }
        match hl.run(click(10.0, 10.0, false)).await {
            Reply::Error { code, message, .. } => {
                assert_eq!(code, ErrorCode::BadArgs);
                assert!(message.contains("new screenshot"), "{message}");
            }
            r => panic!("{r:?}"),
        }
    }

    #[tokio::test]
    async fn no_frame_yet_is_an_error() {
        let (mut hl, _rx, _a, _c) = backend(0, 0);
        match hl.connect("t", false).await {
            Reply::Ok { text } => assert!(text.contains("no desktop image yet"), "{text}"),
            r => panic!("{r:?}"),
        }
        assert_eq!(
            code(&hl.run(click(1.0, 1.0, true)).await),
            Some(ErrorCode::Session)
        );
    }

    #[tokio::test]
    async fn scroll_sends_vertical_wheel_notches() {
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        assert!(is_ok(
            &hl.run(Command::Scroll {
                x: 10.0,
                y: 20.0,
                amount: -2,
                relative: false
            })
            .await
        ));
        let ev = drain(&rxs);
        assert_eq!(ev.len(), 3);
        for e in &ev[1..] {
            match e {
                FastPathInputEvent::MouseEvent(m) => {
                    assert_eq!(m.flags, PointerFlags::VERTICAL_WHEEL);
                    assert_eq!(m.number_of_wheel_rotation_units, -120);
                }
                e => panic!("{e:?}"),
            }
        }
    }

    #[tokio::test]
    async fn secret_text_audited_without_text() {
        let (mut hl, rxs, audited, _c) = backend(100, 100);
        hl.connect("till-01", false).await;
        let r = hl
            .run(Command::TypeText {
                text: "hunter2ä".into(),
                secret: true,
                source: None,
                stored: None,
            })
            .await;
        match &r {
            Reply::Ok { text } => assert!(!text.contains("hunter2"), "{text}"),
            r => panic!("{r:?}"),
        }
        assert_eq!(drain(&rxs).len(), 16);
        let a = lock(&audited).join("\n");
        assert!(!a.contains("hunter2"), "{a}");
        assert!(a.contains("till-01: type_text (secret, 8 chars)"), "{a}");
    }

    #[tokio::test]
    async fn type_text_reports_skipped_chars() {
        let (mut hl, _rx, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        match hl
            .run(Command::TypeText {
                text: "a😀b".into(),
                secret: false,
                source: None,
                stored: None,
            })
            .await
        {
            Reply::Ok { text } => {
                assert!(text.contains("typed 2 characters"), "{text}");
                assert!(text.contains("skipped 1"), "{text}");
            }
            r => panic!("{r:?}"),
        }
    }

    #[tokio::test]
    async fn batch_stops_at_first_error() {
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        let r = hl
            .run(Command::Batch {
                steps: vec![
                    Command::Key {
                        combo: "Enter".into(),
                        secret: false,
                    },
                    Command::Key {
                        combo: "NoSuchKey".into(),
                        secret: false,
                    },
                    Command::Key {
                        combo: "Tab".into(),
                        secret: false,
                    },
                ],
            })
            .await;
        match r {
            Reply::Error {
                code,
                completed_steps,
                ..
            } => {
                assert_eq!(code, ErrorCode::BadArgs);
                assert_eq!(completed_steps, Some(1));
            }
            r => panic!("{r:?}"),
        }
        assert_eq!(drain(&rxs).len(), 2, "only Enter down/up was sent");
    }

    #[tokio::test]
    async fn invalid_command_rejected() {
        let (mut hl, _rx, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        let r = hl
            .run(Command::Wait {
                change: false,
                stable_ms: None,
                timeout_ms: 10,
            })
            .await;
        assert_eq!(code(&r), Some(ErrorCode::BadArgs));
    }

    #[tokio::test]
    async fn wait_sees_change() {
        let (s, _rx, shared) = stub(100, 100);
        let slot = Arc::new(Mutex::new(Some(s)));
        let mut hl = Headless::with_connector(move |_t, _f, _slot| {
            let s = lock(&slot).take().unwrap();
            Box::pin(async move { Ok(s) })
        })
        .with_audit(|_, _| {});
        hl.connect("t", false).await;
        let sh = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            lock(&sh.watch).on_update(Instant::now());
        });
        let r = hl
            .run(Command::Wait {
                change: true,
                stable_ms: None,
                timeout_ms: 5000,
            })
            .await;
        assert_eq!(r, ok("changed"));
        let r = hl
            .run(Command::Wait {
                change: true,
                stable_ms: None,
                timeout_ms: 100,
            })
            .await;
        assert_eq!(r, ok("timeout"));
    }

    #[tokio::test]
    async fn ended_session_reports_not_connected() {
        let (s, _rx, shared) = stub(100, 100);
        let slot = Arc::new(Mutex::new(Some(s)));
        let mut hl = Headless::with_connector(move |_t, _f, _slot| {
            let s = lock(&slot).take().unwrap();
            Box::pin(async move { Ok(s) })
        })
        .with_audit(|_, _| {});
        hl.connect("t", false).await;
        shared.end("the till ended the session: bye");
        match hl.run(click(1.0, 1.0, false)).await {
            Reply::Error { code, message, .. } => {
                assert_eq!(code, ErrorCode::NotConnected);
                assert!(message.contains("bye"), "{message}");
            }
            r => panic!("{r:?}"),
        }
    }

    #[tokio::test]
    async fn idle_timeout_stops_session() {
        let (hl, _rx, audited, _c) = backend(100, 100);
        let mut hl = hl.with_idle(Duration::from_millis(100));
        hl.connect("t", false).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(hl.conn.as_ref().unwrap().session.stopped());
        assert!(lock(&audited).iter().any(|a| a.contains("idle timeout")));
        assert_eq!(
            code(&hl.run(click(1.0, 1.0, false)).await),
            Some(ErrorCode::NotConnected)
        );
    }

    #[tokio::test]
    async fn shutdown_stops_session() {
        let (mut hl, _rx, audited, _c) = backend(100, 100);
        hl.connect("t", false).await;
        let input = hl.conn.as_ref().unwrap().session.input.clone();
        hl.shutdown().await;
        assert!(lock(&input).is_none());
        assert!(hl.conn.is_none());
        assert!(lock(&audited).iter().any(|a| a.contains("shutdown")));
        hl.shutdown().await; // idempotent
    }

    #[tokio::test]
    async fn host_in_use_without_force_stops_session() {
        let (s, _rx, _shared) = stub(0, 0);
        let input = s.input.clone();
        let flag = AtomicBool::new(true);
        let r = await_first_frame(s, &flag, false, Duration::from_secs(2)).await;
        match r {
            Err(Reply::Error { code, message, .. }) => {
                assert_eq!(code, ErrorCode::InUse);
                assert_eq!(message, MSG_IN_USE);
            }
            _ => panic!("expected InUse"),
        }
        assert!(lock(&input).is_none(), "session must be stopped");
    }

    #[tokio::test]
    async fn host_in_use_ignored_with_force() {
        let (s, _rx, _shared) = stub(100, 100);
        let flag = AtomicBool::new(true);
        assert!(await_first_frame(s, &flag, true, Duration::from_secs(2))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn first_frame_timeout_still_connects() {
        let (s, _rx, _shared) = stub(0, 0);
        let flag = AtomicBool::new(false);
        let s = await_first_frame(s, &flag, false, Duration::from_millis(100))
            .await
            .ok()
            .unwrap();
        assert!(!s.has_frame());
    }

    #[test]
    fn connect_errors_map_to_codes() {
        let e = map_connect_error("t", "D\\u", &CoreError::ExistingSession);
        assert_eq!(code(&e.reply), Some(ErrorCode::ExistingSession));
        assert!(!e.logon_rejected);
        let e = map_connect_error("t", "D\\u", &CoreError::LogonRejected("denied".into()));
        assert_eq!(code(&e.reply), Some(ErrorCode::Session));
        assert!(e.logon_rejected);
        let e = map_connect_error("t", "D\\u", &CoreError::Refused);
        assert!(!e.logon_rejected);
    }

    #[test]
    fn sink_copies_dirty_region() {
        struct F(Vec<u8>);
        impl FrameView for F {
            fn data(&self) -> &[u8] {
                &self.0
            }
            fn width(&self) -> u16 {
                4
            }
            fn height(&self) -> u16 {
                2
            }
        }
        let shared = Arc::new(Shared::default());
        let mut sink = Sink {
            shared: shared.clone(),
            copier: FrameCopier::new(),
        };
        let full = UpdateRegion {
            left: 0,
            top: 0,
            right: 3,
            bottom: 1,
        };
        sink.on_graphics_update(&F(vec![1; 32]), full);
        let one = UpdateRegion {
            left: 1,
            top: 1,
            right: 1,
            bottom: 1,
        };
        sink.on_graphics_update(&F(vec![9; 32]), one);
        let f = lock(&shared.frame);
        assert_eq!((f.w, f.h), (4, 2));
        let px = |x: usize, y: usize| f.rgba[(y * 4 + x) * 4];
        assert_eq!((px(1, 1), px(0, 1), px(1, 0)), (9, 1, 1));
        assert_eq!(lock(&shared.watch).mark(), 2);
    }
    /// A fake session thread: once input closes (stop) it waits for `gate`,
    /// then marks `released` and signals done, like the real thread after
    /// `disconnect()`.
    fn fake_thread(
        slot: &PendingSlot,
        gate: Option<oneshot::Receiver<()>>,
    ) -> (Session, Arc<AtomicBool>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<FastPathInputEvent>>(8);
        let (done_tx, done_rx) = oneshot::channel();
        let released = Arc::new(AtomicBool::new(false));
        let r2 = released.clone();
        tokio::spawn(async move {
            while rx.recv().await.is_some() {}
            if let Some(g) = gate {
                let _ = g.await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            r2.store(true, Ordering::SeqCst);
            let _ = done_tx.send(());
        });
        let s = Session::start(tx, Arc::new(Shared::default()), done_rx, slot);
        (s, released)
    }

    #[tokio::test]
    async fn shutdown_during_connect_waits_for_session() {
        let released: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::default();
        let r2 = released.clone();
        let mut hl = Headless::with_connector(move |_t, _f, slot| {
            let r2 = r2.clone();
            Box::pin(async move {
                let (_s, rel) = fake_thread(&slot, None);
                *lock(&r2) = Some(rel);
                // Start-up never finishes (slow logon / RDP).
                std::future::pending::<()>().await;
                unreachable!()
            })
        })
        .with_audit(|_, _| {});
        // A signal cancels the pending connect, as select! in main does.
        let r = tokio::time::timeout(Duration::from_millis(100), hl.connect("t", false)).await;
        assert!(r.is_err(), "connect must still be pending");
        let rel = lock(&released).clone().unwrap();
        assert!(!rel.load(Ordering::SeqCst));
        hl.shutdown().await;
        assert!(
            rel.load(Ordering::SeqCst),
            "shutdown must stop the starting session and wait for its release"
        );
        assert!(lock(&hl.pending).is_none());
    }

    #[tokio::test]
    async fn retry_after_startup_timeout_reaps_old_session() {
        let calls = Arc::new(AtomicUsize::new(0));
        let gate_tx: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::default();
        let first_released: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::default();
        let (c2, g2, f2) = (calls.clone(), gate_tx.clone(), first_released.clone());
        let mut hl = Headless::with_connector(move |_t, _f, slot| {
            let n = c2.fetch_add(1, Ordering::SeqCst);
            let (g2, f2) = (g2.clone(), f2.clone());
            Box::pin(async move {
                if n == 0 {
                    // Start-up timed out; the thread is still winding down
                    // until the test opens the gate.
                    let (tx, rx) = oneshot::channel();
                    *lock(&g2) = Some(tx);
                    let (_s, rel) = fake_thread(&slot, Some(rx));
                    *lock(&f2) = Some(rel);
                    Err(session_err("connecting to t timed out"))
                } else {
                    let (s, _rel) = fake_thread(&slot, None);
                    Ok(s)
                }
            })
        })
        .with_audit(|_, _| {})
        .with_release_wait(Duration::from_millis(200));
        assert_eq!(
            code(&hl.connect("t", false).await),
            Some(ErrorCode::Session)
        );
        assert!(
            lock(&hl.pending).is_some(),
            "abandoned session stays pending"
        );
        // Still winding down: no second session is started on top of it.
        match hl.connect("t", false).await {
            Reply::Error { message, .. } => {
                assert!(message.contains("previous connection attempt"), "{message}")
            }
            r => panic!("{r:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Once the old thread can finish, the retry reaps it first.
        lock(&gate_tx).take().unwrap().send(()).unwrap();
        assert!(is_ok(&hl.connect("t", false).await));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(lock(&first_released)
            .as_ref()
            .unwrap()
            .load(Ordering::SeqCst));
        // The new session owns its release signal; disconnect waits for it.
        assert!(lock(&hl.pending).is_none());
        assert!(hl.conn.as_ref().unwrap().session.done.is_some());
    }

    #[tokio::test]
    async fn take_over_audited_as_fact() {
        let (s, _rx, _shared) = stub(100, 100);
        let flag = AtomicBool::new(true);
        let s = await_first_frame(s, &flag, true, Duration::from_secs(1))
            .await
            .ok()
            .unwrap();
        assert!(s.took_over);
        let slot = Arc::new(Mutex::new(Some(s)));
        let audited: Audited = Arc::default();
        let a2 = audited.clone();
        let mut hl = Headless::with_connector(move |_t, _f, _slot| {
            let s = lock(&slot).take().unwrap();
            Box::pin(async move { Ok(s) })
        })
        .with_audit(move |t, a| lock(&a2).push(format!("{t}: {a}")));
        match hl.connect("till-01", true).await {
            Reply::Ok { text } => assert!(text.contains("took the till over"), "{text}"),
            r => panic!("{r:?}"),
        }
        let a = lock(&audited).join("\n");
        assert!(a.contains("till-01: connect (force"), "{a}");
        assert!(a.contains("till-01: take-over of a logged-on user"), "{a}");
        // Force without a logged-on user: no take-over claimed.
        let (s, _rx, _shared) = stub(100, 100);
        let s = await_first_frame(s, &AtomicBool::new(false), true, Duration::from_secs(1))
            .await
            .ok()
            .unwrap();
        assert!(!s.took_over);
    }

    /// A backend whose only session is `s`.
    fn backend_with(s: Session) -> Headless {
        let slot = Arc::new(Mutex::new(Some(s)));
        Headless::with_connector(move |_t, _f, _slot| {
            let s = lock(&slot).take().unwrap();
            Box::pin(async move { Ok(s) })
        })
        .with_audit(|_, _| {})
    }

    #[tokio::test]
    async fn view_only_session_refuses_input() {
        let shared = Arc::new(Shared::default());
        {
            let mut f = lock(&shared.frame);
            f.rgba = vec![0; 100 * 100 * 4];
            f.w = 100;
            f.h = 100;
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        let mut hl = backend_with(Session::new(tx, shared, None, true));
        match hl.connect("t", false).await {
            Reply::Ok { text } => assert!(text.contains("view only"), "{text}"),
            r => panic!("{r:?}"),
        }
        for c in [
            click(1.0, 1.0, false),
            Command::TypeText {
                text: "x".into(),
                secret: false,
                source: None,
                stored: None,
            },
            Command::Batch {
                steps: vec![
                    Command::Wait {
                        change: false,
                        stable_ms: Some(1),
                        timeout_ms: 10,
                    },
                    Command::Key {
                        combo: "Enter".into(),
                        secret: false,
                    },
                ],
            },
        ] {
            assert_eq!(hl.run(c).await, exec::view_only());
        }
        assert!(rx.try_recv().is_err(), "nothing was sent");
        // Looking and waiting still work.
        assert!(matches!(
            hl.run(Command::Screenshot {
                region: None,
                max_width: None
            })
            .await,
            Reply::Image { .. }
        ));
        assert!(is_ok(
            &hl.run(Command::Wait {
                change: true,
                stable_ms: None,
                timeout_ms: 10,
            })
            .await
        ));
    }

    /// Whether `ev` leaves no key or button pressed.
    fn nothing_held(ev: &[FastPathInputEvent]) -> bool {
        let mut h = exec::Held::new();
        h.track(ev);
        h.is_empty()
    }

    #[tokio::test]
    async fn shutdown_releases_a_button_held_by_a_cancelled_click() {
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        // A signal cancels the click between button down and up.
        let r =
            tokio::time::timeout(Duration::from_millis(5), hl.run(click(5.0, 5.0, false))).await;
        assert!(r.is_err(), "click must still be running");
        let sent = drain(&rxs);
        assert!(!nothing_held(&sent), "button is down");
        hl.shutdown().await;
        let after = drain(&rxs);
        assert_eq!(
            mouse_pos(&after),
            vec![(PointerFlags::LEFT_BUTTON, 5, 5)],
            "released before the session stops"
        );
        let all: Vec<_> = sent.into_iter().chain(after).collect();
        assert!(nothing_held(&all));
    }

    #[tokio::test]
    async fn disconnect_releases_held_keys() {
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        let s = &hl.conn.as_ref().unwrap().session;
        s.send(vec![FastPathInputEvent::KeyboardEvent(
            sccm_rc_core::rdp::KeyboardFlags::empty(),
            0x1D,
        )])
        .await
        .unwrap();
        assert!(is_ok(&hl.run(Command::Disconnect).await));
        assert!(nothing_held(&drain(&rxs)));
        // Nothing held: nothing extra is sent.
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        assert!(is_ok(&hl.run(click(1.0, 1.0, false)).await));
        let n = drain(&rxs).len();
        hl.run(Command::Disconnect).await;
        assert_eq!(n, 3);
        assert!(drain(&rxs).is_empty());
    }

    #[tokio::test]
    async fn idle_timeout_releases_held_input() {
        let (hl, rxs, _a, _c) = backend(100, 100);
        let mut hl = hl.with_idle(Duration::from_millis(100));
        hl.connect("t", false).await;
        let r =
            tokio::time::timeout(Duration::from_millis(5), hl.run(click(5.0, 5.0, false))).await;
        assert!(r.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(hl.conn.as_ref().unwrap().session.stopped());
        assert!(nothing_held(&drain(&rxs)));
    }

    #[tokio::test]
    async fn batch_rejects_screenshot_status_disconnect() {
        let (mut hl, rxs, _a, _c) = backend(100, 100);
        hl.connect("t", false).await;
        for bad in [
            Command::Screenshot {
                region: None,
                max_width: None,
            },
            Command::Status,
            Command::Disconnect,
        ] {
            let r = hl
                .run(Command::Batch {
                    steps: vec![
                        Command::Key {
                            combo: "Enter".into(),
                            secret: false,
                        },
                        bad,
                    ],
                })
                .await;
            match r {
                Reply::Error { code, message, .. } => {
                    assert_eq!(code, ErrorCode::BadArgs);
                    assert_eq!(
                        message,
                        "screenshot/status/disconnect are not allowed in batch"
                    );
                }
                r => panic!("{r:?}"),
            }
        }
        assert!(drain(&rxs).is_empty(), "nothing runs before the check");
        assert!(hl.conn.as_ref().unwrap().shot.is_none());
    }
}
