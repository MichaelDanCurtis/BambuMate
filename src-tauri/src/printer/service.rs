//! Owns the printer connection. Keeps the latest state and connection
//! state, and emits `printer://state` (at most twice a second) and
//! `printer://connection`.
//!
//! # Restarts
//!
//! Callers (`start`, `stop`, Save in Settings) are synchronous and may run on
//! any thread. They update the live state at once, under `live`'s lock, and
//! then hand the connection change to one spawned **sequencer** task
//! ([`sequence`]) over a channel. Only the sequencer starts and ends client
//! tasks, one command at a time: before it starts a new client it waits for
//! the old one to send its MQTT DISCONNECT (at most `STOP_GRACE`), so two
//! sessions to the printer never overlap. No lock is held across an await:
//! the sequencer owns the running client outright, and `live` is only
//! locked for short, synchronous updates.
//!
//! A restart for the same printer (same serial) keeps the merged report and
//! the derived state, so a printer that only sends deltas doesn't go blank
//! while the per-printer `pushall` limit is closed. A save that changes
//! nothing the connection uses (IP, serial, pin, access code) doesn't
//! restart it at all. If a client ends without a state that needs the user
//! (for example it panicked), the sequencer starts it again with backoff.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::async_runtime::JoinHandle;
use tokio::sync::{mpsc, oneshot, watch};

use super::client::{
    self, Backoff, ClientEvent, ClientParams, ConnectionState, TestOutcome, Timing,
};
use super::filament_index::{FilamentIndex, PrinterTarget};
use super::hms::{ErrorView, HmsCatalog};
use super::settings::{valid_serial, PrinterConfig};
use super::slots::{compute_slots_with, preset_needs_cloud_sync, SlotView, EXTERNAL_AMS_ID};
use super::state::{parse_report, PrinterState, Report, ReportMerger};
use super::tls::{client_config, normalize_fingerprint, PrinterCertVerifier, RejectionSlot};
use crate::history::{RefinementHistory, SlotAssignment};
use crate::journal::recorder::Recorder;
use crate::journal::watch::{observe, unwatched, Fresh, JournalEvent, WatchState};
use crate::slicer::settings::PresetIndex;

pub const STATE_EVENT: &str = "printer://state";
pub const CONNECTION_EVENT: &str = "printer://connection";
/// `printer://state` is emitted at most once per this interval.
const EMIT_INTERVAL: Duration = Duration::from_millis(500);
/// How long a replaced or stopped client gets to send its MQTT DISCONNECT
/// before it is aborted.
const STOP_GRACE: Duration = Duration::from_secs(1);
/// The longest wait before restarting a client that ended on its own.
const RESTART_MAX: Duration = Duration::from_secs(60);
/// How long app exit waits for the print journal's queued writes.
const JOURNAL_FLUSH: Duration = Duration::from_secs(2);
/// How often a Test connection against the running printer re-reads the
/// live connection while it waits for a result.
const LIVE_TEST_POLL: Duration = Duration::from_millis(100);
/// The preset folders are checked for changes at most this often.
const INDEX_RECHECK: Duration = Duration::from_secs(60);

/// Where the filament ID index gets Bambu Studio's presets: in the app, the
/// slicer's cached [`PresetIndex`]. `None` when Bambu Studio isn't found.
/// Blocking: it may read the preset folders.
pub type PresetSource = Arc<dyn Fn() -> Option<Arc<PresetIndex>> + Send + Sync>;

/// The filament ID index and what it was built for. Locked only briefly,
/// never together with `live`, and never while presets load or the index
/// builds.
struct FilamentCache {
    source: Option<PresetSource>,
    index: Option<Arc<FilamentIndex>>,
    /// The printer and the install/sync generation the index was built for.
    built_for: Option<(PrinterTarget, u64)>,
    /// The presets it was built from. The slicer's cache hands back the same
    /// `Arc` until a preset folder changes.
    built_from: Option<Arc<PresetIndex>>,
    /// When the preset folders were last checked.
    checked: Option<Instant>,
    /// A refresh runs. At most one does.
    building: bool,
    /// A refresh was asked for while one ran: that one checks again before
    /// it ends, so the request isn't lost.
    pending: bool,
    /// The index couldn't be built and that was logged. Cleared by the next
    /// build that succeeds, so a failure is logged once, not every minute.
    warned: bool,
    /// The install/sync generation: [`crate::profile::presets_generation`]
    /// in the app.
    generation: fn() -> u64,
}

impl FilamentCache {
    fn new() -> Self {
        Self {
            source: None,
            index: None,
            built_for: None,
            built_from: None,
            checked: None,
            building: false,
            pending: false,
            warned: false,
            generation: crate::profile::presets_generation,
        }
    }

    /// Whether a refresh should run now. Never while one runs or without
    /// presets. Otherwise, when the printer, its nozzle or the install
    /// generation changed, or a minute has passed since the folders were
    /// checked.
    fn due(&self, target: &PrinterTarget, generation: u64, now: Instant) -> bool {
        if self.building || self.source.is_none() {
            return false;
        }
        self.stale(target, generation, now)
    }

    /// Whether the index is out of date for `target` and `generation`, or
    /// the folders are due a check. Only the folder check waits a minute.
    fn stale(&self, target: &PrinterTarget, generation: u64, now: Instant) -> bool {
        self.built_for.as_ref() != Some(&(target.clone(), generation))
            || self
                .checked
                .is_none_or(|t| now.saturating_duration_since(t) >= INDEX_RECHECK)
    }

    /// Asks for a refresh. `true` when the caller is to start one: it is
    /// then marked as running. A request while one runs is remembered
    /// instead, and the running one checks again before it ends.
    fn request(&mut self, target: &PrinterTarget, now: Instant) -> bool {
        if self.source.is_none() {
            return false;
        }
        if self.building {
            self.pending = true;
            return false;
        }
        if !self.due(target, (self.generation)(), now) {
            return false;
        }
        self.building = true;
        true
    }

    /// Stores what a refresh found: the new index, or, when there is none,
    /// no index at all, so slots carry no detection. `failure` is logged
    /// once until a build succeeds again.
    fn store(
        &mut self,
        target: PrinterTarget,
        generation: u64,
        presets: Option<Arc<PresetIndex>>,
        built: Result<FilamentIndex, &'static str>,
    ) {
        match built {
            Ok(index) => {
                self.index = Some(Arc::new(index));
                self.warned = false;
            }
            Err(why) => {
                self.index = None;
                if !std::mem::replace(&mut self.warned, true) {
                    tracing::warn!("the filament ID index couldn't be built: {why}");
                }
            }
        }
        self.built_for = Some((target, generation));
        self.built_from = presets;
    }
}

/// Clears `building` if a refresh ends by panicking. A refresh that ends
/// normally clears it itself and forgets this guard.
struct Building<'a>(&'a Mutex<FilamentCache>);

impl Drop for Building<'_> {
    fn drop(&mut self) {
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        cache.building = false;
        cache.pending = false;
    }
}

/// The printer the filament ID index picks variants for: the model from
/// `get_version` or settings, and the active nozzle's diameter. `None`
/// unless the printer is connected and has reported: slot data is only
/// trusted while connected.
fn target_of(live: &Live) -> Option<PrinterTarget> {
    if live.connection != ConnectionState::Connected {
        return None;
    }
    let state = live.state.as_ref()?;
    let model = live
        .model
        .clone()
        .or_else(|| live.config.as_ref().map(|c| c.model.clone()))
        .unwrap_or_default();
    let nozzle = state
        .nozzles
        .iter()
        .find(|n| state.active_nozzle == Some(n.id))
        .or_else(|| state.nozzles.first())
        .and_then(|n| n.diameter);
    Some(PrinterTarget {
        model: model.trim().to_string(),
        nozzle,
    })
}

/// Where the service's events go: the webview in the app, a recorder in tests.
pub trait PrinterEvents: Send + Sync + 'static {
    fn state(&self, view: &PrinterView);
    fn connection(&self, state: &ConnectionState);
    /// The printer `serial` verified against a Bambu CA for the first time.
    fn ca_verified(&self, _serial: &str) {}
}

pub struct TauriEvents(pub tauri::AppHandle);

impl PrinterEvents for TauriEvents {
    fn state(&self, view: &PrinterView) {
        use tauri::Emitter;
        let _ = self.0.emit(STATE_EVENT, view);
    }
    fn connection(&self, state: &ConnectionState) {
        use tauri::Emitter;
        let _ = self.0.emit(CONNECTION_EVENT, state);
    }
    fn ca_verified(&self, serial: &str) {
        let (app, serial) = (self.0.clone(), serial.to_string());
        // The settings store writes a file: off the event path.
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(e) = super::settings::mark_ca_verified(&app, &serial) {
                tracing::warn!(%serial, "could not record the CA-verified printer: {e}");
            }
        });
    }
}

/// The printer as the Printer page shows it. Payload of `printer://state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterView {
    pub configured: bool,
    pub printer: Option<PrinterSummary>,
    pub connection: ConnectionState,
    /// The last known state; kept while disconnected.
    pub state: Option<PrinterState>,
    pub slots: Vec<SlotView>,
    pub errors: Vec<ErrorView>,
}

impl PrinterView {
    /// The view when no printer is set up.
    pub fn unconfigured() -> Self {
        Self {
            configured: false,
            printer: None,
            connection: ConnectionState::Disconnected,
            state: None,
            slots: Vec::new(),
            errors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterSummary {
    pub ip: String,
    pub serial: String,
    pub name: String,
    /// From `get_version` when connected, else from settings.
    pub model: String,
    pub firmware: Option<String>,
    /// This printer has verified against a Bambu CA before.
    #[serde(default)]
    pub ca_verified: bool,
}

/// The client parameters for a real printer: MQTT port 8883 and Bambu's
/// bundled CAs (or the pinned fingerprint). Used by `start` and by Test
/// connection. A serial the verifier can't use is a user-facing error.
pub fn client_params(config: &PrinterConfig, access_code: String) -> Result<ClientParams, String> {
    let serial = valid_serial(&config.serial)
        .ok_or("Enter the printer's serial number (letters and digits).")?;
    let rejection = RejectionSlot::default();
    let verifier = PrinterCertVerifier::bambu(
        &serial,
        config.pinned_fingerprint.as_deref(),
        rejection.clone(),
    )
    .map_err(|e| format!("Could not set up the printer's certificate check: {e}"))?;
    Ok(ClientParams {
        host: config.ip.clone(),
        port: client::MQTT_PORT,
        serial,
        access_code,
        tls: client_config(Arc::new(verifier))?,
        rejection,
    })
}

/// A pin in comparable form: normalized hex, `None` when blank.
fn pin_key(pin: Option<&str>) -> Option<String> {
    pin.map(normalize_fingerprint).filter(|p| !p.is_empty())
}

fn code_digest(code: &str) -> [u8; 32] {
    Sha256::digest(code.trim().as_bytes()).into()
}

/// What the running client connects with. Two saves with the same key need
/// no restart. The access code is kept only as a digest.
#[derive(Clone, PartialEq, Eq)]
struct ConnKey {
    host: String,
    port: u16,
    serial: String,
    pin: Option<String>,
    code: [u8; 32],
}

impl ConnKey {
    fn new(config: &PrinterConfig, params: &ClientParams) -> Self {
        Self {
            host: params.host.clone(),
            port: params.port,
            serial: params.serial.clone(),
            pin: pin_key(config.pinned_fingerprint.as_deref()),
            code: code_digest(&params.access_code),
        }
    }
}

/// The print journal's recorder and the watcher state it is fed with.
struct JournalLink {
    recorder: Recorder,
    watch: WatchState,
    /// The printer the watcher follows; `None` until one is configured.
    serial: Option<String>,
}

impl JournalLink {
    /// The connection changed: until the job is reported active again,
    /// an end isn't watched.
    fn unwatch(&mut self) {
        self.watch = unwatched(&self.watch);
    }

    /// Follows printer `serial` from now on. The same printer (a
    /// reconnect, a stop and start, a settings edit) keeps its job, now
    /// unwatched. Another printer can't report on the old one's job, so
    /// that job is recorded as unknown and nothing carries over.
    fn follow(&mut self, serial: &str) {
        let other = self
            .serial
            .as_deref()
            .is_some_and(|s| !s.trim().eq_ignore_ascii_case(serial.trim()));
        if other {
            self.close_job();
        }
        self.serial = Some(serial.to_string());
    }

    /// No printer any more: its job is recorded as unknown, and the next
    /// printer configured starts from nothing.
    fn forget_printer(&mut self) {
        self.close_job();
        self.serial = None;
    }

    /// Records the open job as unknown (no end time) and starts the
    /// watcher from nothing, with no calibration memory either.
    fn close_job(&mut self) {
        if let Some(job) = self.watch.job.take() {
            self.recorder
                .record(vec![JournalEvent::Lost { key: job.key }]);
        }
        self.watch = WatchState::default();
    }
}

/// What the camera needs to know about the printer, read in one lock.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraFacts {
    pub config: Option<PrinterConfig>,
    pub connected: bool,
    /// A report has arrived since connecting.
    pub has_state: bool,
    /// From `get_version` when connected, else from settings.
    pub model: String,
    pub ipcam: Option<crate::printer::state::IpCam>,
}

struct Live {
    config: Option<PrinterConfig>,
    /// The running client's parameters; `None` once stopped.
    key: Option<ConnKey>,
    connection: ConnectionState,
    /// A full report has arrived since the connection last changed, so
    /// `state` is at least as new as anything a test could read.
    heard_full: bool,
    merger: ReportMerger,
    state: Option<PrinterState>,
    model: Option<String>,
    firmware: Option<String>,
    assignments: Vec<SlotAssignment>,
    /// preset_path → needs cloud sync, refreshed when assignments load.
    cloud_sync: HashMap<String, bool>,
    hms: Option<Arc<HmsCatalog>>,
    hms_loading: bool,
    /// Bumped on every start and stop, so a stopped client's late events
    /// are ignored.
    generation: u64,
    /// `None` until `attach_journal`. Kept across `reset`; `configure`
    /// closes its job when another printer is configured.
    journal: Option<JournalLink>,
}

impl Live {
    fn empty(generation: u64) -> Self {
        Self {
            config: None,
            key: None,
            connection: ConnectionState::Disconnected,
            heard_full: false,
            merger: ReportMerger::default(),
            state: None,
            model: None,
            firmware: None,
            assignments: Vec::new(),
            cloud_sync: HashMap::new(),
            hms: None,
            hms_loading: false,
            generation,
            journal: None,
        }
    }

    /// Starts from nothing at `generation`, keeping the journal link, now
    /// unwatched.
    fn reset(&mut self, generation: u64) {
        let mut journal = self.journal.take();
        *self = Live::empty(generation);
        if let Some(link) = journal.as_mut() {
            link.unwatch();
        }
        self.journal = journal;
    }

    /// The connection state changed: tells the journal watcher, which
    /// counts nothing as watched until the job is reported again.
    fn set_connection(&mut self, state: ConnectionState) {
        self.connection = state;
        self.heard_full = false;
        if let Some(link) = self.journal.as_mut() {
            link.unwatch();
        }
    }

    /// Shows the report a Test connection read, without the journal.
    fn show_tested(&mut self, report: &[u8]) {
        if let Ok(Report::Status { print, full }) = parse_report(report) {
            self.state = Some(self.merger.apply(&print, full));
        }
    }

    /// Feeds one merged report to the journal watcher and queues what it
    /// saw. `fresh` is what the push itself carried. The recorder writes
    /// on its own thread; nothing here waits or touches the database. A
    /// watcher panic (it should never panic) detaches the journal rather
    /// than poisoning the live state.
    fn watch_journal(&mut self, state: &PrinterState, fresh: Fresh<'_>) {
        let Some(link) = self.journal.as_mut() else {
            return;
        };
        let now = chrono::Utc::now().timestamp();
        let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observe(&link.watch, state, fresh, now)
        }));
        let Ok((next, mut events)) = observed else {
            tracing::error!("print journal watcher panicked; prints aren't recorded");
            self.journal = None;
            return;
        };
        link.watch = next;
        if events.is_empty() {
            return;
        }
        let model = self
            .model
            .clone()
            .or_else(|| self.config.as_ref().map(|c| c.model.clone()))
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        for event in &mut events {
            if let JournalEvent::Started(s) = event {
                s.printer_model = model.clone();
            }
        }
        link.recorder.record(events);
    }
}

/// Runs one client connection: `client::run` in the app, a stand-in in tests.
type ClientFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type Runner =
    Arc<dyn Fn(ClientParams, mpsc::Sender<ClientEvent>, Timing) -> ClientFuture + Send + Sync>;

fn real_client() -> Runner {
    Arc::new(|params, events, timing| Box::pin(client::run(params, events, timing)))
}

/// A connection change for the sequencer. `generation` is the live
/// generation the caller set; only the newest command matters.
struct Command {
    generation: u64,
    start: Option<ClientParams>,
    /// Answered once the command is carried out (`shutdown` waits on it).
    done: Option<oneshot::Sender<()>>,
}

struct Inner {
    events: Arc<dyn PrinterEvents>,
    history_db: Option<PathBuf>,
    data_dir: PathBuf,
    hms_url: String,
    timing: Timing,
    live: Mutex<Live>,
    /// Never locked together with `live`.
    filament: Mutex<FilamentCache>,
    dirty: watch::Sender<u64>,
    /// A connection event went out since the last view: send the next view
    /// even if it equals that one, so the page settles on it.
    resend: AtomicBool,
    /// The full report the last Test connection read; see
    /// [`PrinterService::keep_tested_report`]. Locked while `live` is, so a
    /// Save at the same moment finds the report in one place or the other.
    tested: Mutex<Option<TestedReport>>,
    /// Held while slot assignments are read and shown, so a slow reader
    /// can't put back an older list. Locked before `live`.
    showing_assignments: Mutex<()>,
    /// To the sequencer, the only task that starts and ends clients.
    commands: mpsc::UnboundedSender<Command>,
}

struct TestedReport {
    serial: String,
    report: Vec<u8>,
    at: Instant,
}

/// One client connection's tasks.
struct Running {
    client: JoinHandle<()>,
    /// Owns the event receiver: ending it makes `client::run` send an MQTT
    /// DISCONNECT and return.
    consumer: JoinHandle<()>,
    generation: u64,
    params: ClientParams,
    started: tokio::time::Instant,
}

impl Running {
    /// Ends the consumer, which drops the receiver so the client takes its
    /// graceful DISCONNECT path, and waits up to `STOP_GRACE` for it before
    /// aborting it.
    async fn retire(self) {
        self.consumer.abort();
        let mut client = self.client;
        if tokio::time::timeout(STOP_GRACE, &mut client).await.is_err() {
            client.abort();
        }
    }
}

#[derive(Clone)]
pub struct PrinterService {
    inner: Arc<Inner>,
}

impl PrinterService {
    /// `history_db` holds slot assignments; `data_dir` holds the HMS cache;
    /// `hms_url` is `hms::HMS_URL` in the app.
    pub fn new(
        events: Arc<dyn PrinterEvents>,
        history_db: Option<PathBuf>,
        data_dir: PathBuf,
        hms_url: &str,
        timing: Timing,
    ) -> Self {
        Self::with_runner(events, history_db, data_dir, hms_url, timing, real_client())
    }

    fn with_runner(
        events: Arc<dyn PrinterEvents>,
        history_db: Option<PathBuf>,
        data_dir: PathBuf,
        hms_url: &str,
        timing: Timing,
        runner: Runner,
    ) -> Self {
        let (dirty, dirty_rx) = watch::channel(0u64);
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            events,
            history_db,
            data_dir,
            hms_url: hms_url.to_string(),
            timing,
            live: Mutex::new(Live::empty(0)),
            filament: Mutex::new(FilamentCache::new()),
            dirty,
            resend: AtomicBool::new(false),
            tested: Mutex::new(None),
            showing_assignments: Mutex::new(()),
            commands,
        });
        tauri::async_runtime::spawn(emit_loop(Arc::downgrade(&inner), dirty_rx));
        tauri::async_runtime::spawn(sequence(Arc::downgrade(&inner), commands_rx, runner));
        Self { inner }
    }

    /// What the camera needs to know about the printer, read in one lock.
    pub fn camera_facts(&self) -> CameraFacts {
        let live = self.inner.live.lock().unwrap();
        CameraFacts {
            config: live.config.clone(),
            connected: live.connection == ConnectionState::Connected,
            has_state: live.state.is_some(),
            model: live
                .model
                .clone()
                .or_else(|| live.config.as_ref().map(|c| c.model.clone()))
                .unwrap_or_default()
                .trim()
                .to_string(),
            ipcam: live.state.as_ref().and_then(|s| s.ipcam.clone()),
        }
    }

    /// Connects to the configured printer, replacing any running connection.
    pub fn start(&self, config: PrinterConfig, access_code: String) -> Result<(), String> {
        let params = client_params(&config, access_code)?;
        self.start_with(config, params);
        Ok(())
    }

    /// `start` with explicit client parameters. Tests point it at a local
    /// broker. When the running client already connects with the same IP,
    /// serial, pin and access code, only the config's other fields (name,
    /// model) are updated and the connection is left alone.
    pub fn start_with(&self, config: PrinterConfig, params: ClientParams) {
        let key = ConnKey::new(&config, &params);
        if self.update_in_place(&config, &key) {
            return;
        }
        let generation = self.configure(config, Some(key));
        self.send(Command {
            generation,
            start: Some(params),
            done: None,
        });
    }

    /// Connects again now, after a test showed that the printer answers the
    /// saved settings: a client that couldn't reach it waits up to a minute
    /// between tries, and one it refused has stopped. Does nothing while
    /// connected, or if `config` and `params` aren't what the service connects
    /// with.
    pub fn reconnect(&self, config: &PrinterConfig, params: ClientParams) {
        let key = ConnKey::new(config, &params);
        // Checked and changed under one lock: a Save or Remove at the same
        // moment must not be undone.
        let generation = {
            let mut live = self.inner.live.lock().unwrap();
            if live.key.as_ref() != Some(&key) || live.connection == ConnectionState::Connected {
                return;
            }
            live.generation += 1;
            live.set_connection(ConnectionState::Connecting);
            live.generation
        };
        self.announce(&ConnectionState::Connecting);
        self.send(Command {
            generation,
            start: Some(params),
            done: None,
        });
    }

    /// Takes `config` without a restart if the running client already uses
    /// `key` and isn't stopped on a state that needs the user.
    fn update_in_place(&self, config: &PrinterConfig, key: &ConnKey) -> bool {
        {
            let mut live = self.inner.live.lock().unwrap();
            let unchanged = live.key.as_ref() == Some(key)
                && live.config.is_some()
                && !live.connection.needs_user();
            if !unchanged {
                return false;
            }
            let ca_verified = live.config.as_ref().is_some_and(|c| c.ca_verified);
            let mut config = config.clone();
            config.ca_verified |= ca_verified;
            live.config = Some(config);
        }
        self.mark_dirty();
        true
    }

    fn send(&self, command: Command) {
        // Fails only once the sequencer is gone, i.e. the runtime is ending.
        let _ = self.inner.commands.send(command);
    }

    /// Points the live state at `config` and returns the new generation.
    /// The merged report and derived state are kept when the serial is
    /// unchanged; a different printer starts from nothing.
    fn configure(&self, mut config: PrinterConfig, key: Option<ConnKey>) -> u64 {
        let showing = self.inner.showing_assignments.lock().unwrap();
        let assignments = self.load_assignments(&config.serial);
        let cloud_sync = assignments.as_deref().map(cloud_sync_map);
        let generation = {
            let mut live = self.inner.live.lock().unwrap();
            let tested = self.take_tested_report(&config.serial);
            let generation = live.generation + 1;
            let same_printer = live
                .config
                .as_ref()
                .is_some_and(|c| c.serial == config.serial);
            if same_printer {
                live.generation = generation;
                config.ca_verified |= live.config.as_ref().is_some_and(|c| c.ca_verified);
            } else {
                live.reset(generation);
                live.hms = Some(Arc::new(HmsCatalog::with_base_url(
                    self.inner.data_dir.clone(),
                    Some(&config.serial),
                    &self.inner.hms_url,
                )));
            }
            if let Some(link) = live.journal.as_mut() {
                link.follow(&config.serial);
            }
            live.config = Some(config);
            live.key = key;
            if let Some(report) = tested.filter(|_| live.state.is_none()) {
                live.show_tested(&report);
            }
            live.set_connection(ConnectionState::Connecting);
            // Not read: the same printer keeps its list, another one has none.
            if let (Some(assignments), Some(cloud_sync)) = (assignments, cloud_sync) {
                live.assignments = assignments;
                live.cloud_sync = cloud_sync;
            }
            generation
        };
        drop(showing);
        self.announce(&ConnectionState::Connecting);
        generation
    }

    /// Sends a connection event, and a view after it.
    fn announce(&self, state: &ConnectionState) {
        self.inner.events.connection(state);
        self.inner.resend.store(true, Ordering::SeqCst);
        self.mark_dirty();
    }

    /// Takes the full report Test connection read from printer `serial`.
    /// The test used up the printer's `pushall`, so the live connection
    /// can't ask for a full report for minutes. When this printer is the
    /// configured one, its state becomes this report, unless the live
    /// connection has a full report of its own, which its later updates keep
    /// newer than this one; for another printer it is kept for the
    /// connection a save would start. The print journal isn't told: it
    /// records what the live connection hears, though that is read on top of
    /// this report.
    pub fn keep_tested_report(&self, serial: &str, report: Vec<u8>) {
        let mut live = self.inner.live.lock().unwrap();
        if live.config.as_ref().is_some_and(|c| c.serial == serial) {
            if live.heard_full {
                return;
            }
            live.show_tested(&report);
            drop(live);
            self.mark_dirty();
            self.schedule_filament_refresh();
            return;
        }
        *self.inner.tested.lock().unwrap() = Some(TestedReport {
            serial: serial.to_string(),
            report,
            at: Instant::now(),
        });
    }

    /// The kept report, if it is this printer's and no older than the
    /// `pushall` limit: after that the live connection gets its own. Another
    /// printer's stays, for when that one is saved.
    fn take_tested_report(&self, serial: &str) -> Option<Vec<u8>> {
        let mut tested = self.inner.tested.lock().unwrap();
        tested
            .take_if(|t| t.serial == serial)
            .filter(|t| t.at.elapsed() < self.inner.timing.pushall_interval)
            .map(|t| t.report)
    }

    /// Disconnects and forgets the printer's live state. The client gets
    /// `STOP_GRACE` in the background to send its MQTT DISCONNECT.
    pub fn stop(&self) {
        self.stop_inner(None, false);
    }

    /// `stop` for a printer that is removed: its open print can't be
    /// watched any more, so the journal records it as unknown.
    pub fn remove(&self) {
        self.stop_inner(None, true);
    }

    /// No printer is configured (it was removed, or none is set up at app
    /// start): the print the journal follows is recorded as unknown, and
    /// the next printer configured starts from nothing.
    pub fn close_journal_job(&self) {
        if let Some(link) = self.inner.live.lock().unwrap().journal.as_mut() {
            link.forget_printer();
        }
    }

    /// The journal follows printer `serial`, configured but not started
    /// (no access code yet), so a later switch to another printer closes
    /// the print it resumed.
    pub fn follow_journal_printer(&self, serial: &str) {
        if let Some(link) = self.inner.live.lock().unwrap().journal.as_mut() {
            link.follow(serial);
        }
    }

    /// `stop` for app exit: waits for the DISCONNECT (at most `STOP_GRACE`,
    /// plus a margin), so the printer frees the connection slot before the
    /// process ends. Call it outside the async runtime.
    pub fn shutdown(&self) {
        let (done, finished) = oneshot::channel();
        self.stop_inner(Some(done), false);
        // Queued journal writes land before the process ends, while the
        // client sends its DISCONNECT in the background.
        let journal = self.inner.live.lock().unwrap().journal.take();
        if let Some(link) = journal {
            link.recorder.finish(JOURNAL_FLUSH);
        }
        tauri::async_runtime::block_on(async {
            let _ = tokio::time::timeout(STOP_GRACE * 2, finished).await;
        });
    }

    /// Stops the client. `removed`: the printer is gone, so the journal's
    /// print is closed too, in the same lock section, so no `configure`
    /// can land between the two.
    fn stop_inner(&self, done: Option<oneshot::Sender<()>>, removed: bool) {
        let generation = {
            let mut live = self.inner.live.lock().unwrap();
            let generation = live.generation + 1;
            live.reset(generation);
            if removed {
                if let Some(link) = live.journal.as_mut() {
                    link.forget_printer();
                }
            }
            generation
        };
        self.send(Command {
            generation,
            start: None,
            done,
        });
        self.announce(&ConnectionState::Disconnected);
    }

    pub fn connection(&self) -> ConnectionState {
        self.inner.live.lock().unwrap().connection.clone()
    }

    pub fn config(&self) -> Option<PrinterConfig> {
        self.inner.live.lock().unwrap().config.clone()
    }

    /// The running printer's config with its connection state, read together.
    pub fn live_connection(&self) -> Option<(PrinterConfig, ConnectionState)> {
        let live = self.inner.live.lock().unwrap();
        live.config
            .clone()
            .map(|config| (config, live.connection.clone()))
    }

    /// Whether a Test connection for `request` would test exactly what the
    /// running client connects with: the same IP, serial and pin, and no
    /// typed access code or the same one.
    pub(crate) fn runs(&self, request: &PrinterConfig, typed_code: Option<&str>) -> bool {
        let live = self.inner.live.lock().unwrap();
        let (Some(config), Some(key)) = (&live.config, &live.key) else {
            return false;
        };
        let same_target = config.ip == request.ip
            && config.serial == request.serial
            && pin_key(config.pinned_fingerprint.as_deref())
                == pin_key(request.pinned_fingerprint.as_deref());
        let same_code = match typed_code.map(str::trim).filter(|c| !c.is_empty()) {
            None => true,
            Some(code) => code_digest(code) == key.code,
        };
        same_target && same_code
    }

    /// Test connection for the printer the service is already connected to
    /// (see [`runs`](Self::runs)): answers from the live connection instead
    /// of opening a second MQTT session to the printer. Waits up to `wait`
    /// for the live connection to settle: connected with a report, or a
    /// failure. `None` when `request` isn't the running printer, or when
    /// the live connection had already failed: that says nothing about the
    /// printer now, and there is no session to be second to.
    pub async fn live_test(
        &self,
        request: &PrinterConfig,
        typed_code: Option<&str>,
        wait: Duration,
    ) -> Option<TestOutcome> {
        if !self.runs(request, typed_code) {
            return None;
        }
        let before = self.connection();
        if before == ConnectionState::Unreachable || before.needs_user() {
            return None;
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let outcome = {
                let live = self.inner.live.lock().unwrap();
                TestOutcome {
                    connection: live.connection.clone(),
                    got_report: live.state.is_some(),
                    model: live.model.clone(),
                }
            };
            let settled = match outcome.connection {
                ConnectionState::Connected => outcome.got_report,
                ConnectionState::Connecting | ConnectionState::Disconnected => false,
                _ => true,
            };
            if settled || tokio::time::Instant::now() >= deadline {
                return Some(outcome);
            }
            tokio::time::sleep(LIVE_TEST_POLL).await;
        }
    }

    pub fn view(&self) -> PrinterView {
        // Read before `live` is locked: the two are never held together.
        let built = {
            let cache = self.filament();
            cache
                .index
                .clone()
                .zip(cache.built_for.as_ref().map(|(t, _)| t.clone()))
        };
        let live = self.inner.live.lock().unwrap();
        // Only while connected, and only an index built for this printer
        // and nozzle: stale slots and another printer's presets detect
        // nothing.
        let target = target_of(&live);
        let index = built
            .filter(|(_, built_for)| target.as_ref() == Some(built_for))
            .map(|(index, _)| index);
        let model = live
            .model
            .clone()
            .or_else(|| live.config.as_ref().map(|c| c.model.clone()))
            .unwrap_or_default();
        let slots = live
            .state
            .as_ref()
            .map(|s| {
                compute_slots_with(
                    s,
                    &live.assignments,
                    &|path| live.cloud_sync.get(path).copied().unwrap_or(false),
                    index.as_deref(),
                )
            })
            .unwrap_or_default();
        let errors = match (&live.state, &live.hms) {
            (Some(s), Some(hms)) => hms.describe(s, Some(model.as_str())),
            _ => Vec::new(),
        };
        PrinterView {
            configured: live.config.is_some(),
            printer: live.config.as_ref().map(|c| PrinterSummary {
                ip: c.ip.clone(),
                serial: c.serial.clone(),
                name: c.name.clone(),
                model: model.clone(),
                firmware: live.firmware.clone(),
                ca_verified: c.ca_verified,
            }),
            connection: live.connection.clone(),
            state: live.state.clone(),
            slots,
            errors,
        }
    }

    /// Records which preset is loaded in a slot. `filament_id` is already
    /// resolved through `inherits`.
    pub fn assign_slot(
        &self,
        ams_id: u32,
        tray_id: u32,
        preset_name: &str,
        filament_id: Option<&str>,
        preset_path: Option<&str>,
    ) -> Result<PrinterView, String> {
        check_slot(ams_id, tray_id)?;
        let serial = self.current_serial()?;
        self.history()?.assign_slot(
            &serial,
            ams_id,
            tray_id,
            preset_name,
            filament_id,
            preset_path,
        )?;
        self.reload_assignments(&serial);
        Ok(self.view())
    }

    pub fn clear_slot(&self, ams_id: u32, tray_id: u32) -> Result<PrinterView, String> {
        check_slot(ams_id, tray_id)?;
        let serial = self.current_serial()?;
        self.history()?.clear_slot(&serial, ams_id, tray_id)?;
        self.reload_assignments(&serial);
        Ok(self.view())
    }

    /// Re-reads assignments and their presets' cloud-sync state, e.g. when
    /// the Printer page opens after the user synced in Bambu Studio.
    pub fn refresh_assignments(&self) {
        self.refresh_assignments_with(&mut |_| None);
    }

    /// `refresh_assignments`, and each assignment stored without a
    /// `filament_id` gets one from `resolve` if it now has one (a user preset
    /// gains its id once it syncs). A resolved id is saved, so it is looked
    /// up only once. Assignments that have an id are never re-resolved.
    pub fn refresh_assignments_with(
        &self,
        resolve: &mut dyn FnMut(&SlotAssignment) -> Option<String>,
    ) {
        let Ok(serial) = self.current_serial() else {
            return;
        };
        let missing = |a: &SlotAssignment| {
            a.filament_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
        };
        let Some(assignments) = self.load_assignments(&serial) else {
            return;
        };
        for a in assignments.iter().filter(|a| missing(a)) {
            let Some(id) = resolve(a).filter(|id| !id.trim().is_empty()) else {
                continue;
            };
            let saved = self.history().and_then(|h| {
                h.set_slot_filament_id(&a.serial, a.ams_id, a.tray_id, &a.preset_name, &id)
            });
            if let Err(e) = saved {
                tracing::warn!("could not save a resolved filament id: {e}");
            }
        }
        // Read again: looking an id up can take seconds, in which another
        // slot may have been assigned.
        self.reload_assignments(&serial);
    }

    /// The configured printer's serial.
    fn current_serial(&self) -> Result<String, String> {
        let live = self.inner.live.lock().unwrap();
        Ok(live_serial(&live).ok_or("No printer configured")?)
    }

    fn history(&self) -> Result<RefinementHistory, String> {
        let path = self
            .inner
            .history_db
            .as_ref()
            .ok_or("The app data folder is unavailable")?;
        RefinementHistory::new(path)
    }

    /// `None` if they can't be read: that is not the same as having none.
    fn load_assignments(&self, serial: &str) -> Option<Vec<SlotAssignment>> {
        self.history()
            .and_then(|h| h.list_slot_assignments(serial))
            .inspect_err(|e| tracing::warn!("could not load slot assignments: {e}"))
            .ok()
    }

    /// Re-reads `serial`'s assignments. They are dropped if that printer was
    /// replaced or removed while they were read; a reconnect changes nothing
    /// about them.
    fn reload_assignments(&self, serial: &str) {
        let _showing = self.inner.showing_assignments.lock().unwrap();
        let Some(assignments) = self.load_assignments(serial) else {
            return;
        };
        let cloud_sync = cloud_sync_map(&assignments);
        {
            let mut live = self.inner.live.lock().unwrap();
            if live_serial(&live).as_deref() != Some(serial) {
                return;
            }
            live.assignments = assignments;
            live.cloud_sync = cloud_sync;
        }
        self.mark_dirty();
    }

    /// Records prints in the journal from now on. Call once, before `start`.
    pub fn attach_journal(&self, recorder: Recorder, watch: WatchState) {
        self.inner.live.lock().unwrap().journal = Some(JournalLink {
            recorder,
            watch,
            serial: None,
        });
    }

    /// Gives the filament ID index its presets. Call once at startup; until
    /// then no slot shows a detected profile.
    pub fn use_presets(
        &self,
        source: impl Fn() -> Option<Arc<PresetIndex>> + Send + Sync + 'static,
    ) {
        self.filament().source = Some(Arc::new(source));
    }

    fn filament(&self) -> MutexGuard<'_, FilamentCache> {
        self.inner
            .filament
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn filament_target(&self) -> Option<PrinterTarget> {
        target_of(&self.inner.live.lock().unwrap())
    }

    /// The cached index, whatever printer it was built for. `view` reads the
    /// cache itself, with what it was built for, in one lock.
    #[cfg(test)]
    pub(crate) fn filament_index(&self) -> Option<Arc<FilamentIndex>> {
        self.filament().index.clone()
    }

    /// Rebuilds the filament ID index on a blocking thread when it is due.
    /// Cheap enough to call on every report: it only compares the printer
    /// and the install generation, and reads the clock.
    pub fn schedule_filament_refresh(&self) {
        let Some(target) = self.filament_target() else {
            return;
        };
        if !self.filament().request(&target, Instant::now()) {
            return;
        }
        let service = self.clone();
        tauri::async_runtime::spawn_blocking(move || service.run_filament_refresh());
    }

    /// The refresh [`schedule_filament_refresh`](Self::schedule_filament_refresh)
    /// started, which is marked as running. Refreshes again while requests
    /// came in during the last one, then clears the mark.
    fn run_filament_refresh(&self) {
        let guard = Building(&self.inner.filament);
        loop {
            if let Some(target) = self.filament_target() {
                self.refresh_filament_index(target);
            }
            let mut cache = self.filament();
            if !std::mem::take(&mut cache.pending) {
                cache.building = false;
                drop(cache);
                std::mem::forget(guard);
                return;
            }
        }
    }

    /// Checks the presets and rebuilds the index if the printer, the
    /// presets or the install generation changed. Blocking: it may read the
    /// preset folders. No lock is held while presets load or the index
    /// builds, and a panic in either leaves no index rather than a stuck one.
    fn refresh_filament_index(&self, target: PrinterTarget) {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let (source, generation) = {
            let cache = self.filament();
            let generation = (cache.generation)();
            if !cache.stale(&target, generation, Instant::now()) {
                return;
            }
            (cache.source.clone(), generation)
        };
        let Some(source) = source else {
            return;
        };
        let presets = match catch_unwind(AssertUnwindSafe(|| source())) {
            Ok(presets) => presets,
            Err(_) => {
                let mut cache = self.filament();
                cache.checked = Some(Instant::now());
                cache.store(target, generation, None, Err("reading the presets failed"));
                drop(cache);
                self.mark_dirty();
                return;
            }
        };
        {
            let mut cache = self.filament();
            cache.checked = Some(Instant::now());
            let same_presets = match (&cache.built_from, &presets) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if same_presets && cache.built_for.as_ref() == Some(&(target.clone(), generation)) {
                return;
            }
        }
        let built = match presets.as_deref() {
            None => Err("Bambu Studio's presets weren't found"),
            Some(p) if p.filament_entries().is_empty() => {
                Err("no Bambu Studio filament presets were found")
            }
            Some(p) => catch_unwind(AssertUnwindSafe(|| FilamentIndex::build(p, &target)))
                .map_err(|_| "building it failed"),
        };
        self.filament().store(target, generation, presets, built);
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.inner.dirty.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Applies one client event if it belongs to the current connection.
    pub(crate) fn handle_event(&self, generation: u64, event: ClientEvent) {
        let mut load_hms: Option<Arc<HmsCatalog>> = None;
        {
            let mut live = self.inner.live.lock().unwrap();
            if live.generation != generation {
                return;
            }
            match event {
                ClientEvent::Connection(state) => {
                    live.set_connection(state.clone());
                    drop(live);
                    self.announce(&state);
                    return;
                }
                ClientEvent::CaVerified => {
                    let Some(config) = live.config.as_mut().filter(|c| !c.ca_verified) else {
                        return;
                    };
                    config.ca_verified = true;
                    let serial = config.serial.clone();
                    drop(live);
                    self.inner.events.ca_verified(&serial);
                    self.mark_dirty();
                    return;
                }
                ClientEvent::Report(bytes) => match parse_report(&bytes) {
                    Err(e) => {
                        tracing::debug!(serial = ?live_serial(&live), "skipping malformed printer report: {e}");
                        return;
                    }
                    Ok(Report::Status { print, full }) => {
                        let state = live.merger.apply(&print, full);
                        live.heard_full |= full;
                        live.watch_journal(&state, Fresh::of(&print));
                        let has_errors = !state.hms.is_empty() || state.print_error.is_some();
                        live.state = Some(state);
                        if has_errors && !live.hms_loading {
                            if let Some(hms) = live.hms.clone().filter(|h| !h.is_loaded()) {
                                live.hms_loading = true;
                                load_hms = Some(hms);
                            }
                        }
                    }
                    Ok(Report::Version { model, firmware }) => {
                        if model.is_some() {
                            live.model = model;
                        }
                        live.firmware = firmware;
                    }
                    Ok(Report::Other) => return,
                },
            }
        }
        self.mark_dirty();
        self.schedule_filament_refresh();
        if let Some(hms) = load_hms {
            let service = self.clone();
            tauri::async_runtime::spawn(async move {
                hms.ensure_loaded(chrono::Utc::now().timestamp()).await;
                service.inner.live.lock().unwrap().hms_loading = false;
                service.mark_dirty();
            });
        }
    }
    /// The client stopped sending events. Unless it stopped on a state that
    /// needs the user, the printer is now disconnected.
    fn client_ended(&self, generation: u64) {
        {
            let mut live = self.inner.live.lock().unwrap();
            if live.generation != generation
                || live.connection.needs_user()
                || live.connection == ConnectionState::Disconnected
            {
                return;
            }
            live.set_connection(ConnectionState::Disconnected);
        }
        self.announce(&ConnectionState::Disconnected);
    }

    /// Whether a client of `generation` that ended on its own should be
    /// started again: the printer is still configured with that generation
    /// and the client didn't stop on a state that needs the user.
    fn wants_restart(&self, generation: u64) -> bool {
        let live = self.inner.live.lock().unwrap();
        live.generation == generation && live.config.is_some() && !live.connection.needs_user()
    }

    fn is_current(&self, generation: u64) -> bool {
        self.inner.live.lock().unwrap().generation == generation
    }

    #[cfg(test)]
    pub(crate) fn configure_for_test(&self, config: PrinterConfig) -> u64 {
        self.configure(config, None)
    }
}

/// Spawns one client and the task that applies its events.
fn launch(
    service: &PrinterService,
    runner: &Runner,
    generation: u64,
    params: ClientParams,
) -> Running {
    let (tx, rx) = mpsc::channel(256);
    Running {
        client: tauri::async_runtime::spawn(runner(params.clone(), tx, service.inner.timing)),
        consumer: tauri::async_runtime::spawn(consume(service.clone(), generation, rx)),
        generation,
        params,
        started: tokio::time::Instant::now(),
    }
}

/// Completes when `running`'s consumer has applied the client's last event
/// (the client ended, or was aborted); never completes when nothing runs.
async fn ended(running: &mut Option<Running>) {
    match running {
        Some(r) => {
            let _ = (&mut r.consumer).await;
        }
        None => std::future::pending().await,
    }
}

/// The sequencer: the only task that starts and ends clients. See the
/// module docs. Ends when the service is dropped.
async fn sequence(
    inner: Weak<Inner>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    runner: Runner,
) {
    let Some(timing) = inner.upgrade().map(|i| i.timing) else {
        return;
    };
    let restart_max = timing.backoff_max.min(RESTART_MAX);
    let mut backoff = Backoff::new(timing.backoff_min, restart_max);
    let mut running: Option<Running> = None;
    // Set while a client that ended on its own waits to be started again.
    let mut restart_at: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(first) = command else { return };
                // Only the newest queued change matters; everyone waiting on
                // an older one is answered once it is carried out.
                let mut command = first;
                let mut waiting = Vec::new();
                while let Ok(next) = commands.try_recv() {
                    if next.generation >= command.generation {
                        waiting.extend(std::mem::replace(&mut command, next).done);
                    } else {
                        waiting.extend(next.done);
                    }
                }
                waiting.extend(command.done.take());
                // Sent before the change that started this client, and only
                // now received.
                if running
                    .as_ref()
                    .is_some_and(|r| r.generation > command.generation)
                {
                    for done in waiting {
                        let _ = done.send(());
                    }
                    continue;
                }
                restart_at = None;
                if let Some(old) = running.take() {
                    old.retire().await;
                }
                if let (Some(params), Some(inner)) = (command.start, inner.upgrade()) {
                    let service = PrinterService { inner };
                    // A start overtaken by a newer change is dropped.
                    if service.is_current(command.generation) {
                        backoff.reset();
                        running = Some(launch(&service, &runner, command.generation, params));
                    }
                }
                for done in waiting {
                    let _ = done.send(());
                }
            }
            _ = ended(&mut running), if restart_at.is_none() => {
                let Some(inner) = inner.upgrade() else { return };
                let service = PrinterService { inner };
                let r = running.as_ref().expect("ended only completes while running");
                if service.wants_restart(r.generation) {
                    // A client that ran well for a while starts the delay over.
                    if r.started.elapsed() >= restart_max {
                        backoff.reset();
                    }
                    let delay = backoff.next_delay();
                    tracing::warn!(delay_ms = delay.as_millis() as u64, "printer client ended unexpectedly; restarting");
                    restart_at = Some(tokio::time::Instant::now() + delay);
                } else {
                    running = None;
                }
            }
            _ = sleep_until_opt(restart_at) => {
                restart_at = None;
                let Some(old) = running.take() else { continue };
                let Some(inner) = inner.upgrade() else { return };
                let service = PrinterService { inner };
                old.client.abort();
                if service.wants_restart(old.generation) {
                    running = Some(launch(&service, &runner, old.generation, old.params));
                }
            }
        }
    }
}

async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// AMS units 0–3 and AMS HT units 128–135 (trays 0–3), and the external
/// spools (`ams_id` 255, trays 254 and 255).
fn check_slot(ams_id: u32, tray_id: u32) -> Result<(), String> {
    let ok = match ams_id {
        0..=3 | 128..=135 => tray_id <= 3,
        EXTERNAL_AMS_ID => matches!(tray_id, 254 | 255),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err("That isn't a slot on this printer.".into())
    }
}

fn cloud_sync_map(assignments: &[SlotAssignment]) -> HashMap<String, bool> {
    assignments
        .iter()
        .filter_map(|a| a.preset_path.clone())
        .map(|p| {
            let needs = preset_needs_cloud_sync(std::path::Path::new(&p));
            (p, needs)
        })
        .collect()
}

/// Applies the client's events until `client::run` returns. After a state
/// that needs the user (wrong code, untrusted certificate, wrong serial)
/// `run` returns on its own; that last state is kept as the connection
/// state, and the client only runs again through `start`/`start_with`
/// once the user saves a new code or trusts the printer.
async fn consume(service: PrinterService, generation: u64, mut rx: mpsc::Receiver<ClientEvent>) {
    while let Some(event) = rx.recv().await {
        if let ClientEvent::Report(bytes) = &event {
            // Debug level at most; capture with
            // RUST_LOG=info,bambumate_tauri::printer::payload=debug
            tracing::debug!(
                target: "bambumate_tauri::printer::payload",
                serial = ?service.config().map(|c| c.serial),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
        service.handle_event(generation, event);
    }
    service.client_ended(generation);
}

fn live_serial(live: &Live) -> Option<String> {
    live.config.as_ref().map(|c| c.serial.clone())
}

/// Emits the view after each change, then waits, so bursts of reports
/// collapse into at most two events a second. A report that changes nothing
/// the page shows (the printer sends one about every second) emits nothing.
async fn emit_loop(inner: Weak<Inner>, mut dirty: watch::Receiver<u64>) {
    let mut last: Option<PrinterView> = None;
    while dirty.changed().await.is_ok() {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let view = PrinterService {
            inner: inner.clone(),
        }
        .view();
        // Cleared after the view is read: a connection event in between
        // marks the view dirty again and sends one more.
        let resend = inner.resend.swap(false, Ordering::SeqCst);
        if resend || last.as_ref() != Some(&view) {
            inner.events.state(&view);
            last = Some(view);
        }
        drop(inner);
        tokio::time::sleep(EMIT_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::recorder::{CountChanges, NoSlices, Recorder as JournalRecorder};
    use crate::journal::store::JournalStore;
    use crate::journal::types::{Outcome, PrintEntry};
    use crate::journal::JournalPaths;
    use crate::printer::client::ConnectionState;
    use crate::printer::slots::SlotStatus;
    use crate::printer::state::fixtures::{GET_VERSION_H2D, H2D_DELTA_PROGRESS, H2D_FULL};
    use crate::printer::testbroker::FakeBroker;
    use crate::printer::tls::testpki::TestCa;
    use crate::slicer::settings::{tests::fake_bambu_root, PresetCache};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    // The pushall limit is process-wide per serial, and the client tests
    // number their serials `0948AB…`; a separate prefix keeps these tests
    // from finding the limit already taken.
    const SERIAL: &str = "0948SV000000001";

    #[derive(Default)]
    struct Recorder {
        states: Mutex<Vec<PrinterView>>,
        connections: Mutex<Vec<ConnectionState>>,
        ca_verified: Mutex<Vec<String>>,
    }

    impl PrinterEvents for Recorder {
        fn state(&self, view: &PrinterView) {
            self.states.lock().unwrap().push(view.clone());
        }
        fn connection(&self, state: &ConnectionState) {
            self.connections.lock().unwrap().push(state.clone());
        }
        fn ca_verified(&self, serial: &str) {
            self.ca_verified.lock().unwrap().push(serial.to_string());
        }
    }

    fn config() -> PrinterConfig {
        config_for(SERIAL)
    }

    fn config_for(serial: &str) -> PrinterConfig {
        PrinterConfig {
            ip: "127.0.0.1".into(),
            serial: serial.into(),
            name: "Workshop".into(),
            model: "H2D".into(),
            pinned_fingerprint: None,
            ca_verified: false,
        }
    }

    fn service(dir: &tempfile::TempDir) -> (PrinterService, Arc<Recorder>) {
        service_with(dir, Timing::default())
    }

    fn service_with(dir: &tempfile::TempDir, timing: Timing) -> (PrinterService, Arc<Recorder>) {
        let rec = Arc::new(Recorder::default());
        // Port 9 (discard) on loopback: the HMS fetch fails fast, offline.
        let svc = PrinterService::new(
            rec.clone(),
            Some(dir.path().join("history.db")),
            dir.path().to_path_buf(),
            "http://127.0.0.1:9/query.php",
            timing,
        );
        (svc, rec)
    }

    /// Polls `check` until it holds. The deadline is generous: a slow CI
    /// runner may take a while over TLS handshakes and task scheduling.
    async fn wait_for(mut check: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "condition not met in 10 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn connects_and_emits_the_state_with_slots() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(SERIAL), SERIAL, "12345678", H2D_FULL)
            .await
            .with_version_reply(GET_VERSION_H2D);
        let rejection = RejectionSlot::default();
        let verifier =
            PrinterCertVerifier::with_trust(&ca.pem, &[], SERIAL, None, rejection.clone()).unwrap();
        svc.start_with(
            config(),
            ClientParams {
                host: "127.0.0.1".into(),
                port: broker.addr.port(),
                serial: SERIAL.into(),
                access_code: "12345678".into(),
                tls: client_config(Arc::new(verifier)).unwrap(),
                rejection,
            },
        );
        wait_for(|| {
            rec.connections
                .lock()
                .unwrap()
                .contains(&ConnectionState::Connected)
        })
        .await;
        wait_for(|| svc.view().slots.len() == 10).await;
        let view = svc.view();
        assert!(view.configured);
        assert_eq!(view.connection, ConnectionState::Connected);
        assert_eq!(view.printer.as_ref().unwrap().serial, SERIAL);
        assert_eq!(view.state.as_ref().unwrap().mc_percent, Some(6));
        assert_eq!(view.errors.len(), 1, "the fixture has one HMS code");
        wait_for(|| {
            rec.states
                .lock()
                .unwrap()
                .iter()
                .any(|v| v.slots.len() == 10)
        })
        .await;
        svc.stop();
    }

    fn broker_params(ca: &TestCa, broker: &FakeBroker, serial: &str, code: &str) -> ClientParams {
        let rejection = RejectionSlot::default();
        let verifier =
            PrinterCertVerifier::with_trust(&ca.pem, &[], serial, None, rejection.clone()).unwrap();
        ClientParams {
            host: "127.0.0.1".into(),
            port: broker.addr.port(),
            serial: serial.into(),
            access_code: code.into(),
            tls: client_config(Arc::new(verifier)).unwrap(),
            rejection,
        }
    }

    #[tokio::test]
    async fn a_state_that_needs_the_user_is_kept_until_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let fast = Timing {
            backoff_min: Duration::from_millis(50),
            backoff_max: Duration::from_millis(200),
            pushall_interval: Duration::from_secs(300),
        };
        let (svc, rec) = service_with(&dir, fast);
        let serial = "0948SV000000002";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        svc.start_with(
            config_for(serial),
            broker_params(&ca, &broker, serial, "87654321"),
        );
        wait_for(|| svc.connection() == ConnectionState::AuthFailed).await;
        // Many backoff periods: the client has returned, and nothing retries
        // or turns the state into Disconnected.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(svc.connection(), ConnectionState::AuthFailed);
        assert!(svc.view().configured);
        assert_eq!(
            *rec.connections.lock().unwrap(),
            [
                ConnectionState::Connecting,
                ConnectionState::Connecting,
                ConnectionState::AuthFailed
            ]
        );
        // A new code restarts the client.
        svc.start_with(
            config_for(serial),
            broker_params(&ca, &broker, serial, "12345678"),
        );
        wait_for(|| svc.connection() == ConnectionState::Connected).await;
        svc.stop();
    }

    async fn start_connected(svc: &PrinterService, ca: &TestCa, broker: &FakeBroker, serial: &str) {
        svc.start_with(
            config_for(serial),
            broker_params(ca, broker, serial, "12345678"),
        );
        wait_for(|| {
            svc.connection() == ConnectionState::Connected && broker.open_connections() == 1
        })
        .await;
    }

    #[tokio::test]
    async fn overlapping_restarts_leave_one_broker_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000003";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        // Two restarts at once, from two threads. Each pins a different
        // certificate, so neither is a no-op.
        let threads: Vec<_> = (0..2)
            .map(|i| {
                let (svc, params) = (svc.clone(), broker_params(&ca, &broker, serial, "12345678"));
                let config = pinned(serial, &format!("AA:0{i}"));
                std::thread::spawn(move || svc.start_with(config, params))
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        wait_for(|| svc.connection() == ConnectionState::Connected).await;
        // Every replaced client ends, however long the runner takes...
        wait_for(|| broker.open_connections() == 1 && broker.disconnect_count() >= 1).await;
        // ...and past the grace period, no other connection is left.
        tokio::time::sleep(STOP_GRACE + Duration::from_millis(500)).await;
        assert_eq!(broker.open_connections(), 1);
        assert!(
            broker.disconnect_count() >= 1,
            "the replaced connection closes with an MQTT DISCONNECT"
        );
        svc.stop();
    }

    /// `config_for(serial)` with a pin: a different connection key, so
    /// `start_with` restarts. The broker's CA still vouches for it.
    fn pinned(serial: &str, pin: &str) -> PrinterConfig {
        PrinterConfig {
            pinned_fingerprint: Some(pin.into()),
            ..config_for(serial)
        }
    }

    fn pushall_count(broker: &FakeBroker) -> usize {
        broker
            .published()
            .iter()
            .filter(|(_, b)| String::from_utf8_lossy(b).contains("pushall"))
            .count()
    }

    fn ams_units(svc: &PrinterService) -> usize {
        svc.view().state.map_or(0, |s| s.ams_units.len())
    }

    #[tokio::test]
    async fn a_restart_for_the_same_printer_keeps_its_state() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000010";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        wait_for(|| ams_units(&svc) > 0).await;
        let before = svc.view().state;

        svc.start_with(
            pinned(serial, "AA:01"),
            broker_params(&ca, &broker, serial, "12345678"),
        );
        // Kept through the restart itself...
        assert_eq!(svc.view().state, before);
        wait_for(|| {
            svc.connection() == ConnectionState::Connected && broker.connection_count() == 2
        })
        .await;
        // ...and after it, although the printer's pushall limit kept the new
        // connection from asking for a full report.
        assert_eq!(pushall_count(&broker), 1);
        assert_eq!(svc.view().state, before);
        assert!(ams_units(&svc) > 0);
        svc.stop();
        assert!(svc.view().state.is_none(), "stop forgets the state");
    }

    #[tokio::test]
    async fn a_different_printer_starts_without_the_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        svc.handle_event(
            generation,
            ClientEvent::Report(GET_VERSION_H2D.as_bytes().to_vec()),
        );
        svc.configure_for_test(config());
        assert!(ams_units(&svc) > 0, "same serial: kept");
        svc.configure_for_test(config_for("0948SV000000098"));
        let view = svc.view();
        assert!(view.state.is_none());
        assert_eq!(view.printer.unwrap().firmware, None);
    }

    #[tokio::test]
    async fn saving_unchanged_connection_settings_does_not_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let serial = "0948SV000000011";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        let events = rec.connections.lock().unwrap().len();

        let renamed = PrinterConfig {
            name: "Garage".into(),
            ..config_for(serial)
        };
        svc.start_with(renamed, broker_params(&ca, &broker, serial, "12345678"));
        assert_eq!(svc.view().printer.unwrap().name, "Garage");
        tokio::time::sleep(STOP_GRACE + Duration::from_millis(300)).await;
        assert_eq!(broker.connection_count(), 1);
        assert_eq!(broker.open_connections(), 1);
        assert_eq!(broker.disconnect_count(), 0);
        assert_eq!(svc.connection(), ConnectionState::Connected);
        assert_eq!(rec.connections.lock().unwrap().len(), events);
        svc.stop();
    }

    #[tokio::test]
    async fn a_restart_never_has_two_open_broker_connections() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000012";
        let ca = TestCa::new("Test Printer CA");
        let broker =
            Arc::new(FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await);
        start_connected(&svc, &ca, &broker, serial).await;

        let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let watching = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let poller = {
            let (broker, most, watching) = (broker.clone(), most.clone(), watching.clone());
            tokio::spawn(async move {
                while watching.load(std::sync::atomic::Ordering::SeqCst) {
                    most.fetch_max(
                        broker.open_connections(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };
        for (i, pin) in ["AA:01", "AA:02", "AA:03"].into_iter().enumerate() {
            svc.start_with(
                pinned(serial, pin),
                broker_params(&ca, &broker, serial, "12345678"),
            );
            wait_for(|| {
                svc.connection() == ConnectionState::Connected && broker.connection_count() == i + 2
            })
            .await;
        }
        watching.store(false, std::sync::atomic::Ordering::SeqCst);
        poller.await.unwrap();
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            broker.disconnect_count(),
            3,
            "each replaced client said goodbye"
        );
        svc.stop();
    }

    #[tokio::test]
    async fn a_test_of_the_running_printer_uses_the_live_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000013";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL)
            .await
            .with_version_reply(GET_VERSION_H2D);
        start_connected(&svc, &ca, &broker, serial).await;
        let wait = Duration::from_secs(5);
        for typed in [None, Some("12345678"), Some(" 12345678 ")] {
            let out = svc.live_test(&config_for(serial), typed, wait).await;
            assert_eq!(
                out,
                Some(TestOutcome {
                    connection: ConnectionState::Connected,
                    got_report: true,
                    model: Some("H2D".into()),
                }),
                "{typed:?}"
            );
        }
        assert_eq!(broker.connection_count(), 1, "no second session");
        // Anything the running client doesn't use needs a real test.
        assert_eq!(
            svc.live_test(&config_for(serial), Some("87654321"), wait)
                .await,
            None
        );
        assert_eq!(
            svc.live_test(&pinned(serial, "AA:01"), None, wait).await,
            None
        );
        let elsewhere = PrinterConfig {
            ip: "10.0.0.66".into(),
            ..config_for(serial)
        };
        assert_eq!(svc.live_test(&elsewhere, None, wait).await, None);
        assert_eq!(
            svc.live_test(&config_for("0948SV000000097"), None, wait)
                .await,
            None
        );
        svc.stop();
        assert_eq!(svc.live_test(&config_for(serial), None, wait).await, None);
    }

    #[tokio::test]
    async fn a_test_after_a_live_failure_is_a_real_test() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000015";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        svc.start_with(
            config_for(serial),
            broker_params(&ca, &broker, serial, "wrong"),
        );
        wait_for(|| svc.connection() == ConnectionState::AuthFailed).await;
        assert!(svc.runs(&config_for(serial), None));
        assert_eq!(
            svc.live_test(&config_for(serial), None, Duration::from_secs(5))
                .await,
            None,
            "the old failure is not the answer"
        );
        svc.stop();
    }

    #[tokio::test]
    async fn the_first_start_shows_the_report_the_test_read() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.keep_tested_report("0948SV000000099", H2D_FULL.as_bytes().to_vec());
        svc.configure_for_test(config());
        assert!(svc.view().state.is_none(), "another printer's report");
        svc.configure_for_test(config_for("0948SV000000099"));
        assert!(svc.view().state.is_some(), "kept for its own printer");

        let (svc, _rec) = service(&dir);
        svc.keep_tested_report(SERIAL, H2D_FULL.as_bytes().to_vec());
        let generation = svc.configure_for_test(config());
        let full = svc.view().state.expect("the test's report");
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_DELTA_PROGRESS.as_bytes().to_vec()),
        );
        let merged = svc.view().state.unwrap();
        assert_eq!(merged.mc_percent, Some(7), "deltas land on top of it");
        assert_eq!(merged.ams_units, full.ams_units);
    }

    #[tokio::test]
    async fn a_save_while_the_tested_report_arrives_still_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        // Both sides wait here, the save first.
        let held = svc.inner.tested.lock().unwrap();
        let save = {
            let svc = svc.clone();
            std::thread::spawn(move || svc.configure_for_test(config()))
        };
        std::thread::sleep(Duration::from_millis(200));
        let test = {
            let svc = svc.clone();
            std::thread::spawn(move || {
                svc.keep_tested_report(SERIAL, H2D_FULL.as_bytes().to_vec());
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
        save.join().unwrap();
        test.join().unwrap();
        assert!(svc.view().state.is_some());
    }

    #[tokio::test]
    async fn assignments_that_cannot_be_read_stay_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.configure_for_test(config());
        svc.assign_slot(0, 0, "Acme PLA", Some("P4d6ae04"), None)
            .unwrap();
        std::fs::write(dir.path().join("history.db"), "not a database").unwrap();
        let count = || svc.inner.live.lock().unwrap().assignments.len();
        svc.refresh_assignments();
        assert_eq!(count(), 1, "a failed refresh");
        svc.configure_for_test(config());
        assert_eq!(count(), 1, "a reconnect");
        svc.configure_for_test(config_for("0948SV000000099"));
        assert_eq!(count(), 0, "another printer");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_reload_never_puts_back_older_assignments() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.configure_for_test(config());
        let preset = dir.path().join("Old.json");
        svc.assign_slot(0, 0, "Old", None, preset.to_str()).unwrap();
        // Reading this .info blocks until the test writes it.
        let info = preset.with_extension("info");
        let made = std::process::Command::new("mkfifo").arg(&info).status();
        assert!(made.unwrap().success());
        let slow = {
            let svc = svc.clone();
            std::thread::spawn(move || svc.reload_assignments(SERIAL))
        };
        // Opens only once the slow reload has its rows and reads the file.
        let mut pipe = std::fs::OpenOptions::new().write(true).open(&info).unwrap();
        let assign = {
            let svc = svc.clone();
            std::thread::spawn(move || svc.assign_slot(0, 0, "New", None, None).map(|_| ()))
        };
        std::thread::sleep(Duration::from_millis(300));
        pipe.write_all(b"setting_id = x\n").unwrap();
        drop(pipe);
        slow.join().unwrap();
        assign.join().unwrap().unwrap();
        let live = svc.inner.live.lock().unwrap();
        assert_eq!(live.assignments[0].preset_name, "New");
    }

    #[tokio::test]
    async fn a_test_after_an_outage_replaces_the_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        for body in [H2D_FULL, H2D_DELTA_PROGRESS] {
            svc.handle_event(generation, ClientEvent::Report(body.as_bytes().to_vec()));
        }
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Unreachable),
        );
        let percent = || svc.view().state.unwrap().mc_percent;
        assert_eq!(percent(), Some(7));

        let mut now: serde_json::Value = serde_json::from_str(H2D_FULL).unwrap();
        now["print"]["mc_percent"] = 64.into();
        let tested = now.to_string().into_bytes();
        svc.keep_tested_report(SERIAL, tested.clone());
        assert_eq!(percent(), Some(64));
        // Nothing is left over to undo a later report.
        assert!(svc.take_tested_report(SERIAL).is_none());

        // Back again: what it heard before the outage is still old news.
        let report = |body: &str| ClientEvent::Report(body.as_bytes().to_vec());
        svc.handle_event(generation, report(H2D_DELTA_PROGRESS));
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Connected),
        );
        svc.keep_tested_report(SERIAL, tested.clone());
        assert_eq!(percent(), Some(64));

        // Once it has its own full report, its updates are the newer ones.
        svc.handle_event(generation, report(H2D_FULL));
        svc.handle_event(generation, report(H2D_DELTA_PROGRESS));
        svc.keep_tested_report(SERIAL, tested);
        assert_eq!(percent(), Some(7));
        assert!(svc.take_tested_report(SERIAL).is_none());
    }

    #[tokio::test]
    async fn a_report_that_changes_nothing_emits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        let report = |body: &str| ClientEvent::Report(body.as_bytes().to_vec());
        svc.handle_event(generation, report(H2D_FULL));
        svc.handle_event(generation, report(H2D_DELTA_PROGRESS));
        let percent = |v: &PrinterView| v.state.as_ref().and_then(|s| s.mc_percent);
        let last_is_7 = || rec.states.lock().unwrap().last().and_then(percent) == Some(7);
        wait_for(last_is_7).await;
        let sent = rec.states.lock().unwrap().len();
        svc.handle_event(generation, report(H2D_DELTA_PROGRESS));
        tokio::time::sleep(EMIT_INTERVAL * 3).await;
        assert_eq!(rec.states.lock().unwrap().len(), sent);
        // A connection event is always followed by a view.
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Connecting),
        );
        wait_for(|| rec.states.lock().unwrap().len() > sent).await;
    }

    #[tokio::test]
    async fn the_first_ca_verified_connection_is_recorded_once() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let serial = "0948SV000000014";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        wait_for(|| svc.config().is_some_and(|c| c.ca_verified)).await;
        assert!(svc.view().printer.unwrap().ca_verified);
        // A restart for the same printer keeps it, and doesn't record it again.
        svc.start_with(
            pinned(serial, "AA:01"),
            broker_params(&ca, &broker, serial, "12345678"),
        );
        assert!(svc.config().unwrap().ca_verified);
        wait_for(|| {
            broker.connection_count() == 2 && svc.connection() == ConnectionState::Connected
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(*rec.ca_verified.lock().unwrap(), [serial.to_string()]);
        svc.stop();
    }

    #[tokio::test]
    async fn a_pinned_only_connection_is_not_ca_verified() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let serial = "0948SV000000015";
        let trusted = TestCa::new("Test Printer CA");
        let other = TestCa::new("Unknown CA");
        let leaf = other.leaf(serial);
        let pin = crate::printer::tls::fingerprint(&leaf.cert_der);
        let broker = FakeBroker::start(&leaf, serial, "12345678", H2D_FULL).await;
        let rejection = RejectionSlot::default();
        let verifier = PrinterCertVerifier::with_trust(
            &trusted.pem,
            &[],
            serial,
            Some(&pin),
            rejection.clone(),
        )
        .unwrap();
        svc.start_with(
            pinned(serial, &pin),
            ClientParams {
                host: "127.0.0.1".into(),
                port: broker.addr.port(),
                serial: serial.into(),
                access_code: "12345678".into(),
                tls: client_config(Arc::new(verifier)).unwrap(),
                rejection,
            },
        );
        wait_for(|| svc.view().state.is_some()).await;
        assert!(!svc.config().unwrap().ca_verified);
        assert!(rec.ca_verified.lock().unwrap().is_empty());
        svc.stop();
    }

    #[tokio::test]
    async fn a_client_that_ends_on_its_own_is_restarted_with_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let rec = Arc::new(Recorder::default());
        let runs = Arc::new(Mutex::new(Vec::<tokio::time::Instant>::new()));
        let runner: Runner = {
            let runs = runs.clone();
            Arc::new(move |_params, events, _timing| {
                let runs = runs.clone();
                Box::pin(async move {
                    let n = {
                        let mut runs = runs.lock().unwrap();
                        runs.push(tokio::time::Instant::now());
                        runs.len()
                    };
                    let _ = events
                        .send(ClientEvent::Connection(ConnectionState::Connected))
                        .await;
                    // The first two runs end at once, as a panic would; the
                    // third keeps going.
                    if n >= 3 {
                        events.closed().await;
                    }
                })
            })
        };
        let timing = Timing {
            backoff_min: Duration::from_millis(100),
            backoff_max: Duration::from_secs(60),
            pushall_interval: Duration::from_secs(300),
        };
        let svc = PrinterService::with_runner(
            rec.clone(),
            Some(dir.path().join("history.db")),
            dir.path().to_path_buf(),
            "http://127.0.0.1:9/query.php",
            timing,
            runner,
        );
        let ca = TestCa::new("Test Printer CA");
        let serial = "0948SV000000016";
        let rejection = RejectionSlot::default();
        let verifier =
            PrinterCertVerifier::with_trust(&ca.pem, &[], serial, None, rejection.clone()).unwrap();
        svc.start_with(
            config_for(serial),
            ClientParams {
                host: "127.0.0.1".into(),
                port: 1,
                serial: serial.into(),
                access_code: "12345678".into(),
                tls: client_config(Arc::new(verifier)).unwrap(),
                rejection,
            },
        );
        wait_for(|| runs.lock().unwrap().len() == 3).await;
        wait_for(|| svc.connection() == ConnectionState::Connected).await;
        let at = runs.lock().unwrap().clone();
        // 100 ms, then 200 ms: the delay doubles.
        assert!(at[1] - at[0] >= Duration::from_millis(100));
        assert!(at[2] - at[1] >= Duration::from_millis(200));
        assert!(rec
            .connections
            .lock()
            .unwrap()
            .contains(&ConnectionState::Disconnected));
        // A stop ends it for good.
        svc.stop();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(runs.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_client_stopped_on_a_state_that_needs_the_user_is_not_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let rec = Arc::new(Recorder::default());
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let goes_away = Arc::new(tokio::sync::Notify::new());
        let runner: Runner = {
            let (runs, goes_away) = (runs.clone(), goes_away.clone());
            Arc::new(move |_params, events, _timing| {
                let goes_away = goes_away.clone();
                let first = runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                Box::pin(async move {
                    let state = if first {
                        ConnectionState::AuthFailed
                    } else {
                        ConnectionState::Connected
                    };
                    let _ = events.send(ClientEvent::Connection(state)).await;
                    if !first {
                        goes_away.notified().await;
                        let gone = ClientEvent::Connection(ConnectionState::Unreachable);
                        let _ = events.send(gone).await;
                        std::future::pending::<()>().await;
                    }
                })
            })
        };
        let timing = Timing {
            backoff_min: Duration::from_millis(20),
            backoff_max: Duration::from_millis(40),
            pushall_interval: Duration::from_secs(300),
        };
        let svc = PrinterService::with_runner(
            rec,
            Some(dir.path().join("history.db")),
            dir.path().to_path_buf(),
            "http://127.0.0.1:9/query.php",
            timing,
            runner,
        );
        let ca = TestCa::new("Test Printer CA");
        let serial = "0948SV000000017";
        let rejection = RejectionSlot::default();
        let verifier =
            PrinterCertVerifier::with_trust(&ca.pem, &[], serial, None, rejection.clone()).unwrap();
        let params = ClientParams {
            host: "127.0.0.1".into(),
            port: 1,
            serial: serial.into(),
            access_code: "12345678".into(),
            tls: client_config(Arc::new(verifier)).unwrap(),
            rejection,
        };
        svc.start_with(config_for(serial), params.clone());
        wait_for(|| svc.connection() == ConnectionState::AuthFailed).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(svc.connection(), ConnectionState::AuthFailed);

        // A test that got through with the same settings starts it again; one
        // with another code or pin, or while connected, changes nothing.
        let mut other = params.clone();
        other.access_code = "87654321".into();
        svc.reconnect(&config_for(serial), other);
        svc.reconnect(&pinned(serial, "AA:00"), params.clone());
        assert_eq!(svc.connection(), ConnectionState::AuthFailed);
        svc.reconnect(&config_for(serial), params.clone());
        wait_for(|| svc.connection() == ConnectionState::Connected).await;
        svc.reconnect(&config_for(serial), params.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A start from before this one that only arrives now doesn't end it:
        // what it reports still shows.
        let (done, answered) = oneshot::channel();
        svc.send(Command {
            generation: 1,
            start: Some(params.clone()),
            done: Some(done),
        });
        answered.await.unwrap();
        goes_away.notify_one();
        wait_for(|| svc.connection() == ConnectionState::Unreachable).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Once the printer is removed, a test that ends late starts nothing.
        svc.stop();
        svc.reconnect(&config_for(serial), params);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(svc.connection(), ConnectionState::Disconnected);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_resolved_filament_id_is_saved_and_only_missing_ids_are_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        // B2 holds P4d6ae04. Assigned before the preset had an id: can't check.
        svc.assign_slot(1, 1, "Mine", None, Some("/u/Mine.json"))
            .unwrap();
        svc.assign_slot(0, 2, "Acme PETG", Some("P0000001"), None)
            .unwrap();
        let b2 = |v: &PrinterView| v.slots.iter().find(|s| s.label == "B2").unwrap().status;
        assert_ne!(b2(&svc.view()), SlotStatus::Matches);

        let mut asked = Vec::new();
        svc.refresh_assignments_with(&mut |a| {
            asked.push(a.preset_name.clone());
            Some("P4d6ae04".into())
        });
        assert_eq!(asked, ["Mine"], "only the assignment without an id");
        assert_eq!(b2(&svc.view()), SlotStatus::Matches);
        // Saved: a plain refresh keeps it.
        svc.refresh_assignments();
        assert_eq!(b2(&svc.view()), SlotStatus::Matches);
    }

    /// Looking a preset's id up can take seconds. A reconnect or another
    /// assignment meanwhile must not be lost from what the page shows.
    #[tokio::test]
    async fn a_slow_refresh_keeps_what_happened_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.configure_for_test(config());
        svc.assign_slot(1, 1, "Mine", None, Some("/u/Mine.json"))
            .unwrap();
        let other = svc.clone();
        svc.refresh_assignments_with(&mut |_| {
            other
                .assign_slot(0, 2, "Acme PETG", Some("P0000001"), None)
                .unwrap();
            other.inner.live.lock().unwrap().generation += 1;
            Some("P4d6ae04".into())
        });
        let live = svc.inner.live.lock().unwrap();
        let mut ids: Vec<_> = live
            .assignments
            .iter()
            .map(|a| (a.preset_name.as_str(), a.filament_id.as_deref()))
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            [("Acme PETG", Some("P0000001")), ("Mine", Some("P4d6ae04"))]
        );
    }

    /// A test connection ends at any moment, also while the printer is being
    /// removed or replaced: what the user did wins.
    #[tokio::test]
    async fn a_reconnect_never_undoes_a_remove_or_save_at_the_same_moment() {
        let dir = tempfile::tempdir().unwrap();
        let runner: Runner =
            Arc::new(|_params, events, _timing| Box::pin(async move { events.closed().await }));
        let timing = Timing {
            backoff_min: Duration::from_millis(20),
            backoff_max: Duration::from_millis(40),
            pushall_interval: Duration::from_secs(300),
        };
        let svc = PrinterService::with_runner(
            Arc::new(Recorder::default()),
            Some(dir.path().join("history.db")),
            dir.path().to_path_buf(),
            "http://127.0.0.1:9/query.php",
            timing,
            runner,
        );
        let ca = TestCa::new("Test Printer CA");
        let params = |serial: &str| {
            let rejection = RejectionSlot::default();
            let verifier =
                PrinterCertVerifier::with_trust(&ca.pem, &[], serial, None, rejection.clone())
                    .unwrap();
            ClientParams {
                host: "127.0.0.1".into(),
                port: 1,
                serial: serial.into(),
                access_code: "12345678".into(),
                tls: client_config(Arc::new(verifier)).unwrap(),
                rejection,
            }
        };
        let (old, new) = ("0948SV000000018", "0948SV000000019");
        for round in 0..60 {
            svc.start_with(config_for(old), params(old));
            let replace = round % 2 == 0;
            let start = Arc::new(std::sync::Barrier::new(2));
            let user = {
                let (svc, start, params) = (svc.clone(), start.clone(), params(new));
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    let _runtime = runtime.enter();
                    start.wait();
                    if replace {
                        svc.start_with(config_for(new), params);
                    } else {
                        svc.stop();
                    }
                })
            };
            let test = {
                let (svc, start, params) = (svc.clone(), start.clone(), params(old));
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    let _runtime = runtime.enter();
                    start.wait();
                    svc.reconnect(&config_for(old), params);
                })
            };
            user.join().unwrap();
            test.join().unwrap();
            let serial = svc
                .inner
                .live
                .lock()
                .unwrap()
                .config
                .clone()
                .map(|c| c.serial);
            assert_eq!(serial.as_deref(), replace.then_some(new), "round {round}");
        }
        svc.stop();
    }

    #[tokio::test]
    async fn stop_disconnects_from_the_broker() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000004";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        svc.stop();
        wait_for(|| broker.open_connections() == 0).await;
        assert_eq!(broker.disconnect_count(), 1);
        assert_eq!(svc.connection(), ConnectionState::Disconnected);
    }

    #[tokio::test]
    async fn shutdown_waits_for_the_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let serial = "0948SV000000005";
        let ca = TestCa::new("Test Printer CA");
        let broker = FakeBroker::start(&ca.leaf(serial), serial, "12345678", H2D_FULL).await;
        start_connected(&svc, &ca, &broker, serial).await;
        // As at app exit: a plain thread, outside any async runtime.
        let exiting = svc.clone();
        std::thread::spawn(move || exiting.shutdown())
            .join()
            .unwrap();
        wait_for(|| broker.disconnect_count() == 1 && broker.open_connections() == 0).await;
        assert!(!svc.view().configured);
    }

    #[tokio::test]
    async fn a_client_that_ends_without_needing_the_user_is_disconnected() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        let (tx, rx) = mpsc::channel(4);
        tx.send(ClientEvent::Connection(ConnectionState::Connected))
            .await
            .unwrap();
        drop(tx);
        consume(svc.clone(), generation, rx).await;
        assert_eq!(svc.connection(), ConnectionState::Disconnected);
        assert_eq!(
            rec.connections.lock().unwrap().last(),
            Some(&ConnectionState::Disconnected)
        );
    }

    #[tokio::test]
    async fn assignments_read_for_a_replaced_printer_are_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.configure_for_test(config());
        svc.assign_slot(0, 0, "Acme PLA", Some("P4d6ae04"), None)
            .unwrap();
        svc.configure_for_test(config_for("0948SV000000099"));
        // A reload that started before the switch finishes after it.
        svc.reload_assignments(SERIAL);
        assert!(svc.inner.live.lock().unwrap().assignments.is_empty());
    }

    #[tokio::test]
    async fn slot_ids_out_of_range_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.configure_for_test(config());
        for (ams, tray) in [
            (4, 0),
            (0, 4),
            (127, 0),
            (136, 0),
            (255, 0),
            (254, 254),
            (255, 256),
        ] {
            assert_eq!(
                svc.assign_slot(ams, tray, "X", None, None).unwrap_err(),
                "That isn't a slot on this printer.",
                "{ams}/{tray}"
            );
            assert!(svc.clear_slot(ams, tray).is_err(), "{ams}/{tray}");
        }
        for (ams, tray) in [(0, 0), (3, 3), (128, 0), (135, 3), (255, 254), (255, 255)] {
            assert!(
                svc.assign_slot(ams, tray, "X", None, None).is_ok(),
                "{ams}/{tray}"
            );
            assert!(svc.clear_slot(ams, tray).is_ok(), "{ams}/{tray}");
        }
    }

    #[test]
    fn client_params_reject_a_blank_serial_with_a_user_facing_error() {
        let mut c = config();
        c.serial = "  ".into();
        assert_eq!(
            client_params(&c, "12345678".into()).unwrap_err(),
            "Enter the printer's serial number (letters and digits)."
        );
        let p = client_params(&config(), "12345678".into()).unwrap();
        assert_eq!((p.host.as_str(), p.port), ("127.0.0.1", client::MQTT_PORT));
        assert_eq!(p.serial, SERIAL);
    }

    #[tokio::test]
    async fn a_burst_of_reports_is_emitted_at_most_twice_a_second() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        let started = tokio::time::Instant::now();
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        for _ in 0..30 {
            svc.handle_event(
                generation,
                ClientEvent::Report(H2D_DELTA_PROGRESS.as_bytes().to_vec()),
            );
        }
        // The last report is emitted in the end, however slow the runner.
        let percent = |v: &PrinterView| v.state.as_ref().and_then(|s| s.mc_percent);
        wait_for(|| {
            rec.states
                .lock()
                .unwrap()
                .last()
                .is_some_and(|v| percent(v) == Some(7))
        })
        .await;
        // One event at once, then at most one per interval since.
        let n = rec.states.lock().unwrap().len();
        let most = 1 + (started.elapsed().as_millis() / EMIT_INTERVAL.as_millis()) as usize;
        assert!((1..=most).contains(&n), "{n} state events, at most {most}");
    }

    #[tokio::test]
    async fn malformed_reports_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        svc.handle_event(generation, ClientEvent::Report(b"{not json".to_vec()));
        assert!(svc.view().state.is_none());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        assert!(svc.view().state.is_some());
    }

    #[tokio::test]
    async fn events_from_a_stopped_connection_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let old = svc.configure_for_test(config());
        let new = svc.configure_for_test(config());
        svc.handle_event(old, ClientEvent::Report(H2D_FULL.as_bytes().to_vec()));
        assert!(svc.view().state.is_none());
        svc.handle_event(new, ClientEvent::Connection(ConnectionState::Connected));
        assert_eq!(svc.connection(), ConnectionState::Connected);
    }

    #[tokio::test]
    async fn assigning_a_slot_persists_and_shows_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );

        let view = svc
            .assign_slot(1, 1, "Acme PLA", Some("P4d6ae04"), None)
            .unwrap();
        let b2 = view.slots.iter().find(|s| s.label == "B2").unwrap();
        assert_eq!(b2.status, SlotStatus::Matches);
        let view = svc
            .assign_slot(0, 2, "Acme PETG", Some("P0000001"), None)
            .unwrap();
        let a3 = view.slots.iter().find(|s| s.label == "A3").unwrap();
        assert_eq!(a3.status, SlotStatus::Different);

        // A restart reloads assignments from the database.
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        assert_eq!(
            svc.view()
                .slots
                .iter()
                .filter(|s| s.assigned_preset.is_some())
                .count(),
            2
        );
        let view = svc.clear_slot(0, 2).unwrap();
        let a3 = view.slots.iter().find(|s| s.label == "A3").unwrap();
        assert_eq!(a3.status, SlotStatus::Unassigned);
    }

    #[tokio::test]
    async fn without_a_printer_assignments_are_refused_and_stop_clears_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, rec) = service(&dir);
        assert_eq!(
            svc.assign_slot(0, 0, "X", None, None).unwrap_err(),
            "No printer configured"
        );
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Report(H2D_FULL.as_bytes().to_vec()),
        );
        svc.stop();
        let view = svc.view();
        assert!(!view.configured);
        assert!(view.state.is_none());
        assert_eq!(
            rec.connections.lock().unwrap().last(),
            Some(&ConnectionState::Disconnected)
        );
    }

    const FINISH: &str =
        r#"{"print":{"command":"push_status","msg":1,"gcode_state":"FINISH","mc_percent":100}}"#;

    fn with_journal(svc: &PrinterService, dir: &tempfile::TempDir) -> JournalPaths {
        let paths = JournalPaths::in_dir(dir.path());
        let (recorder, watch) = JournalRecorder::start(
            paths.clone(),
            Arc::new(NoSlices),
            Arc::new(CountChanges::default()),
        );
        svc.attach_journal(recorder, watch);
        paths
    }

    fn last_entry(paths: &JournalPaths) -> Option<PrintEntry> {
        JournalStore::open(paths).ok()?.last().ok()?
    }

    fn entries(paths: &JournalPaths) -> Vec<PrintEntry> {
        JournalStore::open(paths)
            .and_then(|s| s.list(&Default::default()))
            .unwrap_or_default()
    }

    fn report(svc: &PrinterService, generation: u64, json: &str) {
        svc.handle_event(generation, ClientEvent::Report(json.as_bytes().to_vec()));
    }

    #[tokio::test]
    async fn a_watched_print_is_recorded_in_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        wait_for(|| entries(&paths).len() == 1).await;
        assert_eq!(entries(&paths)[0].outcome, Outcome::Printing);
        report(&svc, generation, FINISH);
        wait_for(|| last_entry(&paths).is_some()).await;
        let e = last_entry(&paths).unwrap();
        assert_eq!(e.outcome, Outcome::Finished);
        assert_eq!(e.name, "T-pose - slim H2D dual AMS riser");
        assert!(e.start_approx, "joined at 6 %");
        assert_eq!(e.printer_model.as_deref(), Some("H2D"));
        assert_eq!(entries(&paths).len(), 1);
    }

    #[tokio::test]
    async fn a_print_that_ends_while_disconnected_is_recorded_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Disconnected),
        );
        report(&svc, generation, FINISH);
        wait_for(|| last_entry(&paths).is_some()).await;
        let e = last_entry(&paths).unwrap();
        assert_eq!((e.outcome, e.ended_at), (Outcome::Unknown, None));
    }

    #[tokio::test]
    async fn a_client_that_ends_leaves_the_print_unwatched() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Connected),
        );
        report(&svc, generation, H2D_FULL);
        svc.client_ended(generation);
        report(&svc, generation, FINISH);
        wait_for(|| last_entry(&paths).is_some()).await;
        assert_eq!(last_entry(&paths).unwrap().outcome, Outcome::Unknown);
    }

    #[tokio::test]
    async fn a_restart_keeps_following_the_same_print() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        wait_for(|| entries(&paths).len() == 1).await;
        // Stop forgets the live state, but the journal still follows the
        // job: the same print seen again is the same entry.
        svc.stop();
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        report(&svc, generation, FINISH);
        wait_for(|| last_entry(&paths).is_some()).await;
        let all = entries(&paths);
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].outcome, Outcome::Finished);
    }

    #[tokio::test]
    async fn an_end_reported_by_the_next_printer_is_not_the_old_print_s() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        let generation = svc.configure_for_test(config_for("0948SV000000009"));
        report(
            &svc,
            generation,
            r#"{"print":{"command":"push_status","msg":0,"gcode_state":"FINISH","subtask_name":"Other","mc_percent":100}}"#,
        );
        wait_for(|| last_entry(&paths).is_some()).await;
        let e = last_entry(&paths).unwrap();
        assert_eq!(e.name, "T-pose - slim H2D dual AMS riser");
        assert_eq!(e.outcome, Outcome::Unknown);
    }

    #[tokio::test]
    async fn without_a_journal_reports_are_handled_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        report(&svc, generation, FINISH);
        assert_eq!(
            svc.view().state.unwrap().gcode_state.as_deref(),
            Some("FINISH")
        );
        assert!(!JournalPaths::in_dir(dir.path()).db.exists());
    }

    const IDLE: &str =
        r#"{"print":{"command":"push_status","msg":0,"gcode_state":"IDLE","mc_percent":0}}"#;

    #[tokio::test]
    async fn a_switch_to_another_printer_never_continues_the_old_print() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        wait_for(|| entries(&paths).len() == 1).await;
        // Printer B prints the same plate: in LAN mode, the same key.
        let generation = svc.configure_for_test(config_for("0948SV000000010"));
        report(&svc, generation, H2D_FULL);
        report(&svc, generation, FINISH);
        wait_for(|| entries(&paths).len() == 2 && last_entry(&paths).is_some()).await;
        wait_for(|| {
            entries(&paths)
                .iter()
                .all(|e| e.outcome != Outcome::Printing)
        })
        .await;
        let all = entries(&paths);
        let (b, a) = (&all[0], &all[1]);
        assert!(a.id < b.id);
        assert_eq!((a.outcome, a.ended_at), (Outcome::Unknown, None), "A's");
        assert_eq!(b.outcome, Outcome::Finished, "B's own entry");
    }

    #[tokio::test]
    async fn the_next_printer_idle_leaves_the_old_print_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        let generation = svc.configure_for_test(config_for("0948SV000000011"));
        report(&svc, generation, IDLE);
        wait_for(|| last_entry(&paths).is_some()).await;
        let all = entries(&paths);
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].outcome, all[0].ended_at), (Outcome::Unknown, None));
    }

    #[tokio::test]
    async fn removing_the_printer_closes_its_print_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        svc.remove();
        wait_for(|| last_entry(&paths).is_some()).await;
        assert_eq!(last_entry(&paths).unwrap().outcome, Outcome::Unknown);
        // The same printer set up again starts a new entry for its print.
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        wait_for(|| entries(&paths).len() == 2).await;
    }

    #[tokio::test]
    async fn with_no_printer_at_start_a_print_left_open_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        JournalStore::open(&paths)
            .unwrap()
            .start(
                &crate::journal::types::NewPrint {
                    job_key: "local:Benchy|".into(),
                    name: "Benchy".into(),
                    gcode_file: None,
                    plate: None,
                    printer_model: None,
                    started_at: 10,
                    start_approx: false,
                },
                10,
            )
            .unwrap();
        let (svc, _rec) = service(&dir);
        with_journal(&svc, &dir);
        svc.close_journal_job();
        wait_for(|| last_entry(&paths).is_some()).await;
        let e = last_entry(&paths).unwrap();
        assert_eq!((e.outcome, e.ended_at), (Outcome::Unknown, None));
    }

    #[tokio::test]
    async fn shutdown_writes_the_journal_s_queued_events() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = with_journal(&svc, &dir);
        let generation = svc.configure_for_test(config());
        report(&svc, generation, H2D_FULL);
        report(&svc, generation, FINISH);
        let exiting = svc.clone();
        std::thread::spawn(move || exiting.shutdown())
            .join()
            .unwrap();
        // No waiting: shutdown returned only once the writer had finished.
        assert_eq!(last_entry(&paths).unwrap().outcome, Outcome::Finished);
    }

    #[tokio::test]
    async fn a_stalled_journal_never_holds_up_reports() {
        /// Slice jobs that can't be read until the test says so.
        struct Stalled(Mutex<std::sync::mpsc::Receiver<()>>);
        impl crate::journal::recorder::SliceJobs for Stalled {
            fn jobs(&self) -> Vec<crate::slicer::jobs::JobView> {
                let _ = self.0.lock().unwrap().recv();
                Vec::new()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let paths = JournalPaths::in_dir(dir.path());
        let (release, stalled) = std::sync::mpsc::channel();
        let (recorder, watch) = JournalRecorder::start(
            paths.clone(),
            Arc::new(Stalled(Mutex::new(stalled))),
            Arc::new(CountChanges::default()),
        );
        svc.attach_journal(recorder, watch);
        let generation = svc.configure_for_test(config());
        // Off the test's thread, so a report that waited on the journal
        // fails the test instead of hanging it. Nothing releases the journal
        // until they are all in: a slow runner only makes this take longer.
        let reports = tokio::task::spawn_blocking({
            let svc = svc.clone();
            move || {
                report(&svc, generation, H2D_FULL);
                for _ in 0..500 {
                    report(&svc, generation, H2D_DELTA_PROGRESS);
                }
            }
        });
        let done = tokio::time::timeout(Duration::from_secs(10), reports).await;
        release.send(()).unwrap();
        assert!(matches!(done, Ok(Ok(()))), "reports waited for the journal");
        report(&svc, generation, FINISH);
        wait_for(|| last_entry(&paths).is_some()).await;
        assert_eq!(last_entry(&paths).unwrap().outcome, Outcome::Finished);
    }

    #[tokio::test]
    async fn a_printer_without_an_access_code_is_followed_for_a_later_switch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        JournalStore::open(&paths)
            .unwrap()
            .start(
                &crate::journal::types::NewPrint {
                    job_key: "local:Benchy|".into(),
                    name: "Benchy".into(),
                    gcode_file: None,
                    plate: None,
                    printer_model: None,
                    started_at: 10,
                    start_approx: false,
                },
                10,
            )
            .unwrap();
        let (svc, _rec) = service(&dir);
        with_journal(&svc, &dir);
        // As at app start with no access code: configured, not started.
        svc.follow_journal_printer(SERIAL);
        svc.follow_journal_printer(SERIAL);
        assert!(
            entries(&paths)[0].outcome == Outcome::Printing,
            "same printer"
        );
        svc.configure_for_test(config_for("0948SV000000012"));
        wait_for(|| last_entry(&paths).is_some()).await;
        let e = last_entry(&paths).unwrap();
        assert_eq!((e.outcome, e.ended_at), (Outcome::Unknown, None));
    }

    /// The test presets, as the slicer's cache hands them out.
    fn presets_from(
        root: &tempfile::TempDir,
    ) -> impl Fn() -> Option<Arc<PresetIndex>> + Send + Sync + 'static {
        let path = root.path().to_path_buf();
        let cache = PresetCache::default();
        move || Some(cache.load(&path, Some("1881310893")))
    }

    /// `presets_from`, counting how often the presets are read.
    fn counted_presets(
        root: &tempfile::TempDir,
    ) -> (
        impl Fn() -> Option<Arc<PresetIndex>> + Send + Sync + 'static,
        Arc<AtomicUsize>,
    ) {
        let load = presets_from(root);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let source = move || {
            counted.fetch_add(1, Ordering::SeqCst);
            load()
        };
        (source, calls)
    }

    /// The install generation, held still: other tests note preset changes
    /// on the process-wide counter at any time.
    fn no_installs() -> u64 {
        0
    }

    fn with_model(model: &str) -> PrinterConfig {
        PrinterConfig {
            model: model.into(),
            ..config()
        }
    }

    fn connected(svc: &PrinterService, generation: u64) {
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Connected),
        );
    }

    fn slot<'a>(v: &'a PrinterView, label: &str) -> &'a SlotView {
        v.slots.iter().find(|s| s.label == label).unwrap()
    }

    fn detected(v: &PrinterView, label: &str) -> Option<String> {
        slot(v, label)
            .detected
            .as_ref()
            .map(|d| d.preset_name.clone())
    }

    fn no_detection(v: &PrinterView) -> bool {
        v.slots
            .iter()
            .all(|s| s.detected.is_none() && !s.not_installed && s.other_nozzle.is_none())
    }

    fn building(svc: &PrinterService) -> bool {
        svc.filament().building
    }

    #[tokio::test]
    async fn a_report_builds_the_filament_index_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, rec) = service(&dir);
        svc.use_presets(presets_from(&root));
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| detected(&svc.view(), "A2").is_some()).await;
        let view = svc.view();
        assert_eq!(
            detected(&view, "A2").as_deref(),
            Some("Bambu PLA Basic @BBL H2C")
        );
        assert!(
            slot(&view, "A3").not_installed,
            "GFG99 isn't in the test presets"
        );
        assert!(!slot(&view, "B4").not_installed, "B4 is empty");
        // The new index reaches the page through `printer://state`. The
        // events emitted before the first report have no slots at all, so
        // the check looks the slot up instead of expecting it.
        wait_for(|| {
            rec.states.lock().unwrap().last().is_some_and(|v| {
                v.slots
                    .iter()
                    .any(|s| s.label == "A2" && s.detected.is_some())
            })
        })
        .await;
    }

    #[tokio::test]
    async fn the_index_follows_a_new_printer_model_without_waiting_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        svc.use_presets(presets_from(&root));
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| detected(&svc.view(), "A2").is_some()).await;
        // Same serial: the state is kept, only the model changes.
        let generation = svc.configure_for_test(with_model("H2S"));
        connected(&svc, generation);
        report(&svc, generation, H2D_DELTA_PROGRESS);
        wait_for(|| detected(&svc.view(), "A2").as_deref() == Some("Bambu PLA Basic @BBL H2S"))
            .await;
    }

    #[tokio::test]
    async fn an_index_built_for_another_printer_is_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        svc.use_presets(presets_from(&root));
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| detected(&svc.view(), "A2").is_some()).await;
        // Before any report from the H2S, the H2C's index doesn't apply.
        let generation = svc.configure_for_test(with_model("H2S"));
        connected(&svc, generation);
        assert!(no_detection(&svc.view()));
    }

    #[tokio::test]
    async fn an_installed_preset_is_picked_up_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        svc.use_presets(presets_from(&root));
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| detected(&svc.view(), "A2").is_some()).await;
        // B2 reports P4d6ae04, which no preset has yet.
        assert!(slot(&svc.view(), "B2").not_installed);
        std::fs::write(
            root.path().join(
                "user/1881310893/filament/base/Acme Matte PLA @Bambu Lab H2C 0.4 nozzle.json",
            ),
            r#"{"name":"Acme Matte PLA @Bambu Lab H2C 0.4 nozzle","inherits":"","from":"User",
               "filament_id":"P4d6ae04","compatible_printers":["Bambu Lab H2C 0.4 nozzle"]}"#,
        )
        .unwrap();
        crate::profile::note_presets_changed();
        report(&svc, generation, H2D_DELTA_PROGRESS);
        wait_for(|| {
            detected(&svc.view(), "B2").as_deref()
                == Some("Acme Matte PLA @Bambu Lab H2C 0.4 nozzle")
        })
        .await;
    }

    #[tokio::test]
    async fn without_presets_no_slot_is_detected_or_marked_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let generation = svc.configure_for_test(config());
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        let view = svc.view();
        assert_eq!(view.slots.len(), 10);
        assert!(no_detection(&view));
        assert!(svc.filament_index().is_none());
    }

    #[tokio::test]
    async fn a_disconnected_printer_s_slots_carry_no_detection() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        svc.use_presets(presets_from(&root));
        let generation = svc.configure_for_test(with_model("H2C"));
        // Reports while connecting build nothing and detect nothing.
        report(&svc, generation, H2D_FULL);
        assert!(!building(&svc));
        assert!(svc.filament_index().is_none());
        assert!(no_detection(&svc.view()));
        connected(&svc, generation);
        report(&svc, generation, H2D_DELTA_PROGRESS);
        wait_for(|| detected(&svc.view(), "A2").is_some()).await;
        svc.handle_event(
            generation,
            ClientEvent::Connection(ConnectionState::Disconnected),
        );
        let view = svc.view();
        assert_eq!(view.slots.len(), 10, "the last state is kept");
        assert!(no_detection(&view), "but stale slots detect nothing");
        connected(&svc, generation);
        assert!(detected(&svc.view(), "A2").is_some());
    }

    #[tokio::test]
    async fn reports_within_a_minute_read_the_presets_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        let (source, calls) = counted_presets(&root);
        svc.use_presets(source);
        svc.filament().generation = no_installs;
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| detected(&svc.view(), "A2").is_some() && !building(&svc)).await;
        for _ in 0..20 {
            report(&svc, generation, H2D_DELTA_PROGRESS);
            svc.schedule_filament_refresh();
        }
        wait_for(|| !building(&svc)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_build_that_panics_detects_nothing_and_waits_for_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        svc.use_presets(move || -> Option<Arc<PresetIndex>> {
            counted.fetch_add(1, Ordering::SeqCst);
            panic!("unreadable presets")
        });
        svc.filament().generation = no_installs;
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| calls.load(Ordering::SeqCst) == 1 && !building(&svc)).await;
        for _ in 0..5 {
            report(&svc, generation, H2D_DELTA_PROGRESS);
        }
        wait_for(|| !building(&svc)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "not retried on every report"
        );
        assert!(svc.filament().warned, "the failure is logged");
        assert!(svc.filament_index().is_none());
        let view = svc.view();
        assert_eq!(view.slots.len(), 10, "the printer view keeps working");
        assert!(no_detection(&view));
    }

    #[tokio::test]
    async fn a_bambu_studio_without_filament_presets_detects_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let (svc, _rec) = service(&dir);
        svc.use_presets(presets_from(&empty));
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        wait_for(|| svc.filament().built_for.is_some() && !building(&svc)).await;
        assert!(svc.filament().warned);
        assert!(svc.filament_index().is_none());
        assert!(
            no_detection(&svc.view()),
            "never \"not installed\" for every slot"
        );
    }

    static COALESCED_GENERATION: AtomicU64 = AtomicU64::new(0);

    fn coalesced_generation() -> u64 {
        COALESCED_GENERATION.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_refresh_asked_for_during_a_build_runs_once_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let root = fake_bambu_root();
        let (svc, _rec) = service(&dir);
        let load = presets_from(&root);
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let entered_tx = Mutex::new(entered_tx);
        let (active, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (active2, most2) = (active.clone(), most.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        svc.use_presets(move || {
            let now = active2.fetch_add(1, Ordering::SeqCst) + 1;
            most2.fetch_max(now, Ordering::SeqCst);
            calls2.fetch_add(1, Ordering::SeqCst);
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv();
            let presets = load();
            active2.fetch_sub(1, Ordering::SeqCst);
            presets
        });
        svc.filament().generation = coalesced_generation;
        let generation = svc.configure_for_test(with_model("H2C"));
        connected(&svc, generation);
        report(&svc, generation, H2D_FULL);
        tokio::task::spawn_blocking(move || entered.recv().unwrap())
            .await
            .unwrap();
        // A preset is installed while the first build reads the presets.
        COALESCED_GENERATION.fetch_add(1, Ordering::SeqCst);
        for _ in 0..10 {
            report(&svc, generation, H2D_DELTA_PROGRESS);
        }
        release.send(()).unwrap();
        release.send(()).unwrap();
        wait_for(|| {
            !building(&svc)
                && svc
                    .filament()
                    .built_for
                    .as_ref()
                    .is_some_and(|(_, g)| *g == 1)
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "ten requests, one rerun");
        assert_eq!(most.load(Ordering::SeqCst), 1, "one build at a time");
        assert!(detected(&svc.view(), "A2").is_some());
    }

    #[test]
    fn a_refresh_is_started_only_when_none_runs() {
        let target = PrinterTarget {
            model: "H2C".into(),
            nozzle: Some(0.4),
        };
        let now = Instant::now();
        let mut cache = FilamentCache::new();
        cache.generation = no_installs;
        assert!(!cache.request(&target, now), "nothing to build from yet");
        cache.source = Some(Arc::new(|| None::<Arc<PresetIndex>>));
        assert!(cache.request(&target, now));
        assert!(cache.building);
        assert!(!cache.request(&target, now), "one refresh at a time");
        assert!(cache.pending, "the running one checks again before it ends");
    }

    #[test]
    fn the_preset_folders_are_checked_at_most_once_a_minute() {
        let target = PrinterTarget {
            model: "H2C".into(),
            nozzle: Some(0.4),
        };
        let now = Instant::now();
        let mut cache = FilamentCache::new();
        assert!(!cache.due(&target, 0, now), "nothing to build from yet");
        cache.source = Some(Arc::new(|| None::<Arc<PresetIndex>>));
        assert!(cache.due(&target, 0, now), "never built");
        cache.built_for = Some((target.clone(), 0));
        cache.checked = Some(now);
        assert!(!cache.due(&target, 0, now + Duration::from_secs(59)));
        assert!(cache.due(&target, 0, now + INDEX_RECHECK));
        assert!(
            cache.due(&target, 1, now),
            "a preset was installed or synced"
        );
        let other_nozzle = PrinterTarget {
            nozzle: Some(0.2),
            ..target.clone()
        };
        assert!(cache.due(&other_nozzle, 0, now));
        let other_model = PrinterTarget {
            model: "H2S".into(),
            ..target.clone()
        };
        assert!(cache.due(&other_model, 0, now));
        cache.building = true;
        assert!(!cache.due(&target, 1, now), "one refresh at a time");
    }
}
