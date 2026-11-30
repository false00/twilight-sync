use crate::{
    audit::Audit,
    config::{self, Identity, Peer, PlayLock, Settings},
    disc::{self, Verified as VerifiedDisc},
    files::{self, CHUNK_SIZE, ensure_safe_path, valid_hash},
    game_file::{self, Format as DiscFormat, Kind as GameFileKind},
    game_layout,
    history::{self, History},
    install::{self, Installed, ReleaseInfo},
    lan::{self, Advertisement, Discovered, Network},
    nx2apple,
    play::{self, ProcessMonitor},
    post_update,
    protocol::{self, Event, Handshake, SecureWriter},
    save_data, save_location, self_update, source_build, sync_policy,
    textures::{self, Activation, Pack},
    totk, totk_update, triforce,
};
use anyhow::{Context, Result, bail, ensure};
use crossbeam_channel::{Receiver, Sender, bounded};
use rand::RngCore;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempPath};
use xxhash_rust::xxh3::Xxh3;

const BACKUP_CLEANUP_WAIT: &str =
    "Wait for cleanup of the previous game installation before playing or changing settings";
const BACKUP_CLEANUP_CANCELLED: &str = "Old-file cleanup cancelled. The new game stays selected; remaining old files were kept. You can play now and retry cleanup later.";

#[derive(Clone)]
pub struct Snapshot {
    pub settings: Settings,
    pub public_key: String,
    pub network: Option<Network>,
    pub devices: Vec<Discovered>,
    pub peer_name: Option<String>,
    pub comparison_code: Option<String>,
    pub local_approved: bool,
    pub remote_approved: bool,
    pub ready: bool,
    pub connecting: bool,
    pub pairing_open: bool,
    pub local_hash: Option<String>,
    pub local_save: Option<save_data::Summary>,
    pub conflict: Option<SaveConflict>,
    pub save_profile: Option<PathBuf>,
    pub save_ready: bool,
    pub remote_hash: Option<String>,
    pub game_running: bool,
    pub remote_game: bool,
    pub pending_save: bool,
    pub pending_iso: bool,
    pub pending_disc_format: Option<DiscFormat>,
    pub game_file_permissions: game_file::Permissions,
    pub game_files_supported: bool,
    pub pending_recovery: bool,
    pub transfer: String,
    pub install_busy: bool,
    pub layout_recovery: bool,
    pub latest_release: Option<ReleaseInfo>,
    pub latest_totk_release: Option<ReleaseInfo>,
    pub selected_release: Option<String>,
    pub installed_versions: [install::VersionState; 3],
    pub texture_busy: bool,
    pub desktop_shortcut_busy: bool,
    pub textures: textures::State,
    pub history: history::Page,
    pub history_preview: Option<HistoryPreview>,
    pub self_updates: self_update::State,
    pub totk: totk::Status,
    pub triforce: totk::Status,
    pub triforce_supported: bool,
    pub nx2apple: nx2apple::Status,
    pub nx2apple_totk: nx2apple::Status,
    pub source: source_build::State,
    pub message: String,
    pub error: Option<String>,
    pub shutdown: bool,
}

impl Snapshot {
    pub fn nx2apple_status(&self, game: nx2apple::Game) -> &nx2apple::Status {
        match game {
            nx2apple::Game::Longshot => &self.nx2apple,
            nx2apple::Game::Totk => &self.nx2apple_totk,
        }
    }

    pub fn nx2apple_busy(&self) -> bool {
        self.nx2apple.busy || self.nx2apple_totk.busy
    }
}

#[derive(Clone, Debug)]
pub struct SaveConflict {
    pub local_hash: String,
    pub remote_hash: String,
    pub base_hash: Option<String>,
    pub base: Option<save_data::Summary>,
    pub remote: Option<save_data::Summary>,
}

#[derive(Clone)]
pub enum HistoryPreviewData {
    Dusklight(save_data::Summary),
    Totk(totk::Summary),
    Triforce(totk::Summary),
}

pub enum NativeCommand {
    Refresh,
    Send,
    Accept(bool),
    SetExecutable(PathBuf),
    Launch {
        local_only: bool,
    },
    Continue {
        expected: Option<String>,
    },
    Resolve {
        local_hash: String,
        remote_hash: String,
        use_remote: bool,
    },
    HistoryPage(Option<String>),
    Restore {
        id: String,
        expected: Option<String>,
    },
    Recover,
    AcceptRecovery(bool),
}

#[derive(Clone)]
pub struct HistoryPreview {
    pub game: protocol::GameId,
    pub id: String,
    pub data: HistoryPreviewData,
}

pub enum Command {
    CreateDesktopShortcut,
    SelectOotProject(source_build::OotProject),
    SetSourcePreference {
        game: protocol::GameId,
        preference: source_build::Preference,
    },
    ResetSourcePreferences,
    CheckSource(protocol::GameId),
    PrepareSourceTools {
        game: protocol::GameId,
        approved: bool,
    },
    InstallSourceSdk {
        game: protocol::GameId,
        setup: source_build::SdkSetup,
        approved: bool,
    },
    BuildSource {
        game: protocol::GameId,
        commit: String,
        preference: source_build::Preference,
        approved: bool,
    },
    ActivateSourceBuild(protocol::GameId),
    CleanupSourceInstalls(protocol::GameId, source_build::OotProject),
    CancelSource,
    Native {
        game: protocol::GameId,
        command: NativeCommand,
    },
    SetNx2AppleFolder {
        game: nx2apple::Game,
        path: PathBuf,
    },
    SetNx2AppleEnabled {
        game: nx2apple::Game,
        enabled: bool,
    },
    SetNx2AppleAutoExport {
        game: nx2apple::Game,
        enabled: bool,
    },
    PreviewNx2Apple(nx2apple::Game),
    SyncNx2AppleNow(nx2apple::Game),
    SyncNx2Apple {
        game: nx2apple::Game,
        expected: Box<nx2apple::Preview>,
        direction: nx2apple::Direction,
        approved: bool,
    },
    DesktopError(String),
    DesktopRecovered(String),
    TrustNetwork,
    OpenPairing,
    Connect(String),
    ApprovePairing,
    RejectPairing,
    SetExecutable(PathBuf),
    SetIso(PathBuf),
    SetIsoEnabled(bool),
    SetStartup(bool),
    SendSave,
    AcceptSave(bool),
    RefreshSave,
    RefreshTotk,
    SendTotk,
    AcceptTotk(bool),
    SetTotkExecutable(PathBuf),
    LaunchTotk {
        local_only: bool,
    },
    ContinueTotk {
        expected: Option<String>,
    },
    ResolveTotk {
        local_hash: String,
        remote_hash: String,
        use_remote: bool,
    },
    TotkHistoryPage(Option<String>),
    RestoreTotk {
        id: String,
        expected: Option<String>,
    },
    RecoverTotk,
    AcceptTotkRecovery(bool),
    Launch,
    ContinueLocal {
        expected: Option<String>,
    },
    ResolveConflict {
        local_hash: String,
        remote_hash: String,
        use_remote: bool,
    },
    Recover,
    AcceptRecovery(bool),
    SendIso,
    SendGameFile(GameFileKind),
    SetGameFileSharing {
        kind: GameFileKind,
        enabled: bool,
    },
    AcceptIso(Option<PathBuf>),
    Install,
    CheckRelease,
    UpdateTotk,
    CheckTotkRelease,
    CheckSelfUpdate,
    CheckSelfUpdateOnOpen,
    SetAutoUpdateChecks(bool),
    UpdateSelf,
    OpenTextureCreator(String),
    CancelTextures,
    ImportTextures {
        source: String,
        version: String,
        path: PathBuf,
        preserve_unmanaged: bool,
    },
    ActivateTextures {
        id: Option<String>,
        preserve_unmanaged: bool,
    },
    RecoverTextures,
    RefreshTextures,
    HistoryPage(Option<String>),
    PreviewHistory {
        game: protocol::GameId,
        id: String,
    },
    ClearHistoryPreview,
    RestoreSnapshot {
        id: String,
        expected: Option<String>,
    },
    Unpair,
    Shutdown,
}

#[derive(Clone)]
pub struct Backend {
    sender: Sender<Input>,
    pub view: Arc<Mutex<Snapshot>>,
}

fn clear_desktop_error(error: &mut Option<String>, detail: &str) {
    if error.as_deref() == Some(detail) {
        *error = None;
    }
}

impl Backend {
    pub fn command(&self, command: Command) -> Result<()> {
        self.sender
            .try_send(Input::Command(command))
            .context("The manager is busy or has stopped")
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.view
            .lock()
            .map(|s| s.clone())
            .map_err(|_| anyhow::anyhow!("Dashboard state is unavailable"))
    }
}

enum Input {
    Command(Command),
    Network(Result<Network>),
    Connected {
        id: u64,
        session: Box<Handshake>,
        expected: Option<String>,
        network: String,
    },
    ConnectFailed(String),
    Frame {
        id: u64,
        event: Event,
    },
    Disconnected {
        id: u64,
        reason: String,
    },
    Installed(Result<Installed>),
    DesktopShortcutCreated(Result<PathBuf>),
    ReleaseChecked {
        game: protocol::GameId,
        result: Result<ReleaseInfo>,
    },
    TotkUpdated(Result<totk_update::Updated>),
    SourceChecked {
        game: protocol::GameId,
        result: Result<(source_build::Plan, Vec<source_build::Prerequisite>)>,
    },
    SourceProgress {
        game: protocol::GameId,
        update: source_build::progress::Update,
    },
    SourceToolsReady {
        game: protocol::GameId,
        result: Result<()>,
    },
    SourceSdkReady {
        game: protocol::GameId,
        setup: source_build::SdkSetup,
        result: Result<(source_build::SdkOutcome, Vec<source_build::Prerequisite>)>,
    },
    SourceBuilt {
        game: protocol::GameId,
        result: Result<source_build::Built>,
    },
    SourceBackupCleaned {
        directory: PathBuf,
        result: Result<String>,
    },
    PostUpdated(Result<post_update::Outcome>),
    SelfUpdateChecked(Result<self_update::Release>),
    SelfUpdatePrepared(Result<self_update::Prepared>),
    SelfUpdateCancelled(Result<()>),
    TextureProgress {
        files: usize,
        bytes: u64,
    },
    TextureStatus {
        message: String,
        cancellable: bool,
    },
    TextureDone(Result<TextureOutcome>),
    Nx2ApplePreviewed {
        game: nx2apple::Game,
        trigger: nx2apple::Trigger,
        result: Result<nx2apple::Preview>,
    },
    Nx2AppleSynced {
        game: nx2apple::Game,
        trigger: nx2apple::Trigger,
        result: Result<nx2apple::Outcome>,
    },
    IsoPrepared {
        id: u64,
        path: PathBuf,
        result: Result<game_file::Verified>,
    },
    IsoVerified {
        channel: u64,
        pending: Box<PendingDisc>,
        result: Result<VerifiedDisc>,
    },
    IsoSent {
        id: u64,
        result: Result<()>,
    },
}

enum TextureOutcome {
    Installed { pack: Pack, activation: Activation },
    Activated(Activation),
    Recovered(Vec<PathBuf>),
}

struct Link {
    id: u64,
    key: String,
    name: Option<String>,
    writer: Arc<Mutex<SecureWriter>>,
    comparison_code: String,
    local_approved: bool,
    remote_approved: bool,
    committed: bool,
    ready: bool,
    deadline: Instant,
    last_seen: Instant,
    game_channels: bool,
    triforce_channels: bool,
    game_files: bool,
}

#[derive(Clone)]
struct RemoteState {
    hash: Option<String>,
    save_ready: bool,
    game: bool,
    lock: Option<PlayLock>,
}

struct PendingSave {
    hash: String,
    expected: Option<String>,
    bytes: Vec<u8>,
    lease: Option<String>,
    deadline: Instant,
}

struct PeerPreview {
    hash: String,
    base: Option<String>,
    summary: save_data::Summary,
    base_summary: Option<save_data::Summary>,
    bytes: Vec<u8>,
}

struct OutgoingIso {
    id: String,
    path: PathBuf,
    hash: String,
    size: u64,
    format: DiscFormat,
    started: bool,
    sent: bool,
    deadline: Instant,
}

struct IsoOffer {
    id: String,
    hash: String,
    size: u64,
    format: DiscFormat,
    deadline: Instant,
}

struct IncomingIso {
    id: String,
    hash: String,
    size: u64,
    format: DiscFormat,
    received: u64,
    sha: Sha256,
    official: Xxh3,
    header: Vec<u8>,
    temporary: NamedTempFile,
    destination: PathBuf,
    last_chunk: Instant,
}

struct PendingDisc {
    id: String,
    hash: String,
    size: u64,
    format: DiscFormat,
    temporary: TempPath,
    destination: PathBuf,
}

struct DiscVerification {
    channel: u64,
    id: String,
    deadline: Instant,
}

struct Engine {
    maintenance: bool,
    root: PathBuf,
    settings: Settings,
    default_profile: PathBuf,
    save_profile: Option<PathBuf>,
    save_location_error: Option<String>,
    identity: Arc<Identity>,
    audit: Audit,
    sender: Sender<Input>,
    view: Arc<Mutex<Snapshot>>,
    network: Option<Network>,
    listener: Option<TcpListener>,
    discovery: Option<UdpSocket>,
    devices: HashMap<String, Discovered>,
    link: Option<Link>,
    remote: Option<RemoteState>,
    remote_preview: Option<PeerPreview>,
    preview_requested: Option<(String, Instant)>,
    pairing_until: Option<Instant>,
    pairing_attempts: u8,
    connecting: Arc<AtomicBool>,
    network_job: bool,
    last_network: Instant,
    last_verified: Instant,
    last_discovery: Instant,
    last_connect: Instant,
    last_ping: Instant,
    last_process: Instant,
    process: ProcessMonitor,
    game_running: bool,
    local_hash: Option<String>,
    local_save: Option<save_data::Summary>,
    previous_hash: Option<String>,
    periodic_save_hash: save_location::HashCache,
    save_valid: bool,
    stable: u8,
    stable_since: Instant,
    child: Option<Child>,
    managed_token: Option<String>,
    launch_pending: Option<String>,
    release_sent: bool,
    pending_save: Option<PendingSave>,
    sent_save: Option<(String, Instant)>,
    pending_recovery: Option<String>,
    requested_recovery: Option<String>,
    iso_offer: Option<IsoOffer>,
    incoming_iso: Option<IncomingIso>,
    outgoing_iso: Option<OutgoingIso>,
    iso_preparing: bool,
    game_file_permissions: game_file::Permissions,
    iso_verifying: Option<DiscVerification>,
    cancel_transfer: Arc<AtomicBool>,
    install_busy: bool,
    layout_recovery: bool,
    compacting_backup: bool,
    post_update_due: bool,
    post_updating: bool,
    #[cfg(test)]
    test_games: Option<PathBuf>,
    latest_release: Option<ReleaseInfo>,
    latest_totk_release: Option<ReleaseInfo>,
    selected_release: Option<String>,
    installed_versions: [install::VersionCache; 3],
    versions_checked: Option<Instant>,
    layout_checked: HashSet<PathBuf>,
    texture_busy: bool,
    desktop_shortcut_busy: bool,
    texture_cancel: Arc<AtomicBool>,
    texture_state: textures::State,
    textures_loaded: bool,
    history: Option<History>,
    history_page: history::Page,
    history_candidate: Option<(String, Instant)>,
    history_last_hash: Option<String>,
    history_cursor: Option<String>,
    history_preview: Option<HistoryPreview>,
    migrated_backups: bool,
    self_updates: self_update::State,
    last_self_update_check: Option<Instant>,
    last_self_update_cleanup: Instant,
    totk: totk::Channel,
    triforce: totk::Channel,
    nx2apple: nx2apple::Status,
    nx2apple_totk: nx2apple::Status,
    nx2apple_auto: [nx2apple::AutoExport; 2],
    source: source_build::State,
    source_cancel: Arc<AtomicBool>,
    transfer: String,
    message: String,
    error: Option<String>,
    fatal: bool,
    shutdown: bool,
    discovery_rejections: u64,
    last_rejection_log: Instant,
}

fn token() -> String {
    let mut bytes = [0; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn texture_game_stopped() -> Result<()> {
    ensure!(
        !ProcessMonitor::default().game_running(),
        "Stop every Dusklight process before changing textures"
    );
    Ok(())
}

fn texture_profile_stopped(
    view: &Arc<Mutex<Snapshot>>,
    default_profile: &Path,
    executable: Option<&Path>,
    profile: &Path,
) -> Result<()> {
    texture_game_stopped()?;
    let snapshot = view
        .lock()
        .map_err(|_| anyhow::anyhow!("Texture status lock is poisoned"))?;
    ensure!(
        !snapshot.remote_game,
        "Stop Dusklight on the paired device before applying textures"
    );
    drop(snapshot);
    ensure!(
        save_location::profile(default_profile, executable)? == profile,
        "Dusklight's profile changed during texture installation; no pack was applied to another profile"
    );
    Ok(())
}

pub fn start() -> Result<Backend> {
    start_manager(true, false)
}

pub fn start_maintenance() -> Result<Backend> {
    start_manager(false, false)
}

pub fn start_storage_cleanup() -> Result<Backend> {
    start_manager(false, true)
}

fn start_manager(desktop: bool, storage_cleanup: bool) -> Result<Backend> {
    let root = config::root_directory()?;
    let instance = config::acquire_instance(&root)?;
    let settings = Settings::load(&root)?;
    let default_profile = save_location::default_profile()?;
    let audit = Audit::new(&root)?;
    let identity = Arc::new(Identity::load(&root)?);
    settings.persist(&root)?;
    if desktop {
        config::set_startup(settings.startup)?;
    }
    audit.record(
        "manager-started",
        None,
        None,
        None,
        if desktop {
            "Startup preference applied; no network trusted implicitly"
        } else {
            "Maintenance session; desktop/startup registration left unchanged"
        },
    )?;
    let (sender, receiver) = bounded(128);
    let mut initial = initial_snapshot(&settings, &identity.public);
    initial.settings.save_file = None;
    let view = Arc::new(Mutex::new(initial));
    let mut engine = Engine::new(
        root,
        settings,
        default_profile,
        identity,
        audit,
        sender.clone(),
        view.clone(),
    );
    engine.maintenance = !desktop;
    thread::Builder::new()
        .name("twilight-manager".into())
        .spawn(move || {
            let _instance = instance;
            if desktop && let Err(error) = engine.command(Command::CreateDesktopShortcut) {
                engine.report(error);
            }
            if let Err(error) = engine.refresh_default_save() {
                engine.report(error);
            }
            if !storage_cleanup && let Err(error) = engine.refresh_history() {
                engine.report(error);
            }
            if !storage_cleanup && let Err(error) = engine.reload_textures() {
                engine.report(error);
            }
            if !storage_cleanup && let Err(error) = engine.initialize_self_updates() {
                engine.report(error);
            }
            if let Err(error) = post_update::recover(&engine.root) {
                engine.report(error);
            }
            match game_file::Permissions::load(&engine.root) {
                Ok(permissions) => engine.game_file_permissions = permissions,
                Err(error) => engine.report(error),
            }
            if let Err(error) = engine.totk.refresh() {
                engine.report(error);
            }
            if let Err(error) = engine.triforce.refresh() {
                engine.report(error);
            }
            if !storage_cleanup {
                engine.message = "Local stores checked. Checking your private LAN...".into();
                engine.publish();
            }
            engine.run_loop(receiver, storage_cleanup);
        })?;
    Ok(Backend { sender, view })
}

#[cfg(any(debug_assertions, test))]
fn ui_smoke_save(hearts: u16, rupees: u16, play_seconds: u64) -> save_data::Summary {
    save_data::Summary {
        game: "GZ2E".into(),
        file_name: "gczelda2".into(),
        modified_at: Some("2026-10-25T14:15:00Z".into()),
        slots: vec![save_data::Slot {
            number: 1,
            player: "Link".into(),
            horse: "Epona".into(),
            play_seconds: Some(play_seconds),
            saved_at: Some("2026-10-25T14:15:00Z".into()),
            life_quarters: hearts * 4,
            hearts,
            heart_pieces: 2,
            rupees,
            stage: "F_SP116".into(),
            room: 0,
            wolf: false,
            items: [0x40, 0x43, 0x44, 0x45, 0x48, 0x60]
                .into_iter()
                .map(|id| save_data::Item {
                    id,
                    name: save_data::item_name(id),
                })
                .collect(),
            equipment: vec![
                "Master Sword".into(),
                "Hylian Shield".into(),
                "Hero's Clothes".into(),
            ],
            arrows: 30,
            bombs: [24, 10, 0],
            poes: 9,
            insects: 2,
            fused_shadows: 3,
            mirror_shards: 1,
            boss_clears: 4,
            deaths: 7,
            clears: 0,
        }],
    }
}

#[cfg(any(debug_assertions, test))]
pub fn ui_smoke_backend(scenario: &str) -> Result<Backend> {
    ui_preview_backend(scenario, Duration::from_secs(20))
}

#[cfg(any(debug_assertions, test))]
pub fn ui_preview_backend(scenario: &str, lifetime: Duration) -> Result<Backend> {
    ensure!(
        (1..=1800).contains(&lifetime.as_secs()),
        "Preview lifetime must be 1 to 1800 seconds"
    );
    ensure!(
        matches!(
            scenario,
            "offline" | "ready" | "pairing" | "connecting" | "attention"
        ),
        "Unknown UI smoke scenario"
    );
    let settings = Settings {
        startup: false,
        name: "UI smoke test".into(),
        ..Settings::default()
    };
    let mut snapshot = initial_snapshot(&settings, &"0".repeat(64));
    snapshot.message =
        "Approve your home network, then pair your other PC to start syncing.".into();
    snapshot.settings.save_file = Some(PathBuf::from(
        r"C:\Users\Player\AppData\Roaming\TwilitRealm\Dusklight\USA\Card A\01-GZ2E-gczelda2.gci",
    ));
    snapshot.save_profile = Some(PathBuf::from(
        r"C:\Users\Player\AppData\Roaming\TwilitRealm\Dusklight",
    ));
    snapshot.save_ready = true;
    if scenario != "offline" {
        let network = Network::from_parts(
            "192.168.10.20".parse()?,
            24,
            "192.168.10.1".parse()?,
            "02-AA-BB-CC-DD-EE",
            "Wi-Fi".into(),
        )?;
        snapshot.settings.network = Some(network.fingerprint.clone());
        snapshot.network = Some(network);
        snapshot.settings.game_exe = Some(PathBuf::from(r"C:\Games\Dusklight\dusklight.exe"));
        snapshot.settings.texture_profile =
            Some(PathBuf::from(r"C:\Users\Player\AppData\Roaming\Dusklight"));
        snapshot.selected_release = Some("v2.0.3".into());
        snapshot.local_hash = Some("a".repeat(64));
        let common_save = ui_smoke_save(8, 230, 54_000);
        let local_save = ui_smoke_save(9, 450, 61_500);
        let partner_save = ui_smoke_save(10, 180, 65_400);
        snapshot.local_save = Some(local_save.clone());
        snapshot.history.stats.commits = 3;
        snapshot.history.stats.blocks = 24;
        snapshot.history.stats.stored_bytes = 104_256;
        snapshot.history.stats.logical_bytes = 12 * files::SAVE_SIZE as u64;
        for sequence in (10..=12).rev() {
            snapshot.history.entries.push(history::Entry {
                id: format!("{sequence:064x}"),
                sequence,
                parent: (sequence > 10).then(|| format!("{:064x}", 10)),
                merge_parent: None,
                game: "GZ2E".into(),
                name: "Adventure".into(),
                hash: if sequence == 12 {
                    "a".repeat(64)
                } else if sequence == 11 {
                    "b".repeat(64)
                } else {
                    format!("{sequence:064x}")
                },
                timestamp: format!("2026-10-20T14:{sequence:02}:00Z"),
                username: "Player".into(),
                device: "0".repeat(64),
                peer: (sequence == 11).then(|| "b".repeat(64)),
                reason: if sequence == 11 {
                    history::Reason::PeerBranch
                } else {
                    history::Reason::Observed
                },
                restored_from: None,
                summary: Some(match sequence {
                    12 => local_save.clone(),
                    11 => partner_save.clone(),
                    _ => common_save.clone(),
                }),
                changes: match sequence {
                    12 => local_save.changes_from(&common_save),
                    11 => partner_save.changes_from(&common_save),
                    _ => Vec::new(),
                },
            });
        }
        snapshot.textures.packs.push(Pack {
            id: "c".repeat(64),
            source: "tp-definitive-edition-plus".into(),
            version: "1.2.0".into(),
            imported: "2026-10-20T12:00:00Z".into(),
            files: 4200,
            bytes: 512 * 1024 * 1024,
            skipped: 2,
        });
        snapshot.textures.active = Some("c".repeat(64));
        if matches!(scenario, "ready" | "attention") {
            snapshot.settings.peer = Some(Peer {
                name: "Legion Go".into(),
                public_key: "b".repeat(64),
            });
            snapshot.peer_name = Some("Legion Go".into());
            snapshot.ready = true;
            snapshot.remote_hash = snapshot.local_hash.clone();
            snapshot.message = "Save copies match. Protected play is available.".into();
        } else if scenario == "pairing" {
            snapshot.peer_name = Some("Legion Go".into());
            snapshot.comparison_code = Some("1234 5678".into());
            snapshot.pairing_open = true;
            snapshot.remote_approved = true;
        } else if scenario == "connecting" {
            snapshot.connecting = true;
            snapshot.pairing_open = true;
        }
        if scenario == "attention" {
            snapshot.pending_save = true;
            snapshot.remote_hash = Some("b".repeat(64));
            snapshot.conflict = Some(SaveConflict {
                local_hash: "a".repeat(64),
                remote_hash: "b".repeat(64),
                base_hash: Some(format!("{:064x}", 10)),
                base: Some(common_save),
                remote: Some(partner_save),
            });
            snapshot.message =
                "Both PCs made progress since the last sync. Both branches are preserved.".into();
        }
    }
    let view = Arc::new(Mutex::new(snapshot));
    let (sender, receiver) = bounded(16);
    let worker_view = view.clone();
    thread::spawn(move || {
        let deadline = Instant::now() + lifetime;
        while Instant::now() < deadline {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(Input::Command(Command::Shutdown)) => break,
                Ok(Input::Command(Command::DesktopError(detail))) => {
                    eprintln!("{detail}");
                    match worker_view.lock() {
                        Ok(mut view) => view.error = Some(detail),
                        Err(error) => {
                            eprintln!("UI smoke state failure: {error}");
                            return;
                        }
                    }
                }
                Ok(Input::Command(Command::DesktopRecovered(detail))) => match worker_view.lock() {
                    Ok(mut view) => {
                        clear_desktop_error(&mut view.error, &detail);
                    }
                    Err(error) => {
                        eprintln!("UI smoke state failure: {error}");
                        return;
                    }
                },
                Ok(_) => match worker_view.lock() {
                    Ok(mut view) => {
                        view.error = Some("UI smoke mode does not perform real actions.".into())
                    }
                    Err(error) => {
                        eprintln!("UI smoke state failure: {error}");
                        return;
                    }
                },
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            }
        }
        match worker_view.lock() {
            Ok(mut view) => view.shutdown = true,
            Err(error) => eprintln!("UI smoke state failure: {error}"),
        }
    });
    Ok(Backend { sender, view })
}

fn initial_snapshot(settings: &Settings, key: &str) -> Snapshot {
    Snapshot {
        settings: settings.clone(),
        public_key: key.into(),
        network: None,
        devices: Vec::new(),
        peer_name: None,
        comparison_code: None,
        local_approved: false,
        remote_approved: false,
        ready: false,
        connecting: false,
        pairing_open: false,
        local_hash: None,
        local_save: None,
        conflict: None,
        save_profile: None,
        save_ready: false,
        remote_hash: None,
        game_running: false,
        remote_game: false,
        pending_save: false,
        pending_iso: false,
        pending_disc_format: None,
        game_file_permissions: game_file::Permissions::default(),
        game_files_supported: false,
        pending_recovery: false,
        transfer: String::new(),
        install_busy: false,
        layout_recovery: false,
        latest_release: None,
        latest_totk_release: None,
        selected_release: None,
        installed_versions: Default::default(),
        texture_busy: false,
        desktop_shortcut_busy: false,
        textures: textures::State::default(),
        history: history::Page::default(),
        history_preview: None,
        self_updates: self_update::State::default(),
        totk: totk::Status::default(),
        triforce: totk::Status::default(),
        triforce_supported: false,
        nx2apple: nx2apple::Status::new(&settings.nx2apple),
        nx2apple_totk: nx2apple::Status::new(&settings.nx2apple_totk),
        source: source_build::State {
            preferences_valid: true,
            ..source_build::State::default()
        },
        message: "Loading compact history and checking your private LAN...".into(),
        error: None,
        shutdown: false,
    }
}

impl Engine {
    fn new(
        root: PathBuf,
        settings: Settings,
        default_profile: PathBuf,
        identity: Arc<Identity>,
        audit: Audit,
        sender: Sender<Input>,
        view: Arc<Mutex<Snapshot>>,
    ) -> Self {
        let now = Instant::now();
        let past = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        let mut totk = totk::Channel::new(root.join("totk-transfers"), totk::default_install());
        totk.identify(&identity.public, audit.username());
        let mut triforce = totk::Channel::for_game(
            root.join("triforce-transfers"),
            triforce::default_install(),
            crate::native::Game::Triforce,
        );
        triforce.identify(&identity.public, audit.username());
        let source = source_build::State::load(&root);
        let (layout_pending, layout_error) = match game_layout::pending(&root) {
            Ok(pending) => (pending, None),
            Err(error) => (
                true,
                Some(format!("Game layout recovery needs attention: {error:#}")),
            ),
        };
        let layout_fatal = layout_error.is_some();
        let nx2apple = nx2apple::Status::new(&settings.nx2apple);
        let nx2apple_totk = nx2apple::Status::new(&settings.nx2apple_totk);
        triforce.status.updating |= nx2apple.recovery_pending;
        totk.status.updating |= nx2apple_totk.recovery_pending;
        Self {
            maintenance: false,
            root,
            settings,
            default_profile,
            save_profile: None,
            save_location_error: None,
            identity,
            audit,
            sender,
            view,
            network: None,
            listener: None,
            discovery: None,
            devices: HashMap::new(),
            link: None,
            remote: None,
            remote_preview: None,
            preview_requested: None,
            pairing_until: None,
            pairing_attempts: 0,
            connecting: Arc::new(AtomicBool::new(false)),
            network_job: false,
            last_network: past,
            last_verified: past,
            last_discovery: past,
            last_connect: past,
            last_ping: past,
            last_process: past,
            process: ProcessMonitor::default(),
            game_running: false,
            local_hash: None,
            local_save: None,
            previous_hash: None,
            periodic_save_hash: save_location::HashCache::default(),
            save_valid: false,
            stable: 0,
            stable_since: Instant::now(),
            child: None,
            managed_token: None,
            launch_pending: None,
            release_sent: false,
            pending_save: None,
            sent_save: None,
            pending_recovery: None,
            requested_recovery: None,
            iso_offer: None,
            incoming_iso: None,
            outgoing_iso: None,
            iso_preparing: false,
            game_file_permissions: game_file::Permissions::default(),
            iso_verifying: None,
            cancel_transfer: Arc::new(AtomicBool::new(false)),
            install_busy: layout_pending,
            layout_recovery: layout_pending,
            compacting_backup: false,
            post_update_due: true,
            post_updating: false,
            #[cfg(test)]
            test_games: None,
            latest_release: None,
            latest_totk_release: None,
            selected_release: None,
            installed_versions: Default::default(),
            versions_checked: None,
            layout_checked: HashSet::new(),
            texture_busy: false,
            desktop_shortcut_busy: false,
            texture_cancel: Arc::new(AtomicBool::new(false)),
            texture_state: textures::State::default(),
            textures_loaded: false,
            history: None,
            history_page: history::Page::default(),
            history_candidate: None,
            history_last_hash: None,
            history_cursor: None,
            history_preview: None,
            migrated_backups: false,
            self_updates: self_update::State::default(),
            last_self_update_check: None,
            last_self_update_cleanup: Instant::now(),
            totk,
            triforce,
            nx2apple,
            nx2apple_totk,
            nx2apple_auto: std::array::from_fn(|_| nx2apple::AutoExport::default()),
            source,
            source_cancel: Arc::new(AtomicBool::new(false)),
            transfer: String::new(),
            message: "Loading compact history and checking your private LAN...".into(),
            error: layout_error,
            fatal: layout_fatal,
            shutdown: false,
            discovery_rejections: 0,
            last_rejection_log: past,
        }
    }

    fn run_loop(&mut self, receiver: Receiver<Input>, storage_cleanup: bool) {
        while !self.shutdown {
            let timeout = if storage_cleanup {
                Duration::from_secs(1)
            } else {
                self.wait_timeout()
            };
            match receiver.recv_timeout(timeout) {
                Ok(input) => {
                    let wire = matches!(&input, Input::Frame { .. });
                    if let Err(error) = self.input(input) {
                        if wire {
                            self.disconnect(&format!("Protocol request rejected: {error:#}"));
                        }
                        self.report(error);
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
            if !storage_cleanup
                && !self.fatal
                && !self.shutdown
                && let Err(error) = self.tick()
            {
                self.report(error);
            }
            self.publish();
        }
        self.disconnect("Manager stopped; any play lock remains durable");
        if let Err(error) = self.audit.record(
            "manager-stopped",
            None,
            None,
            None,
            "Persisted play locks were not cleared",
        ) {
            self.report(error);
        }
        self.shutdown = true;
        self.publish();
    }

    fn wait_timeout(&self) -> Duration {
        let native_active = [&self.totk.status, &self.triforce.status]
            .iter()
            .any(|status| {
                status.running
                    || status.remote_running
                    || status.updating
                    || status.busy
                    || status.pending
                    || status.launch_pending
                    || status.recovery_pending
            });
        if self.link.is_some()
            || self.pairing_open()
            || self.connecting.load(Ordering::Acquire)
            || !self.no_transfer()
            || self.game_running
            || self.child.is_some()
            || self.launch_pending.is_some()
            || self.managed_token.is_some()
            || self.pending_recovery.is_some()
            || self.requested_recovery.is_some()
            || self.install_busy
            || self.layout_recovery
            || self.texture_busy
            || self.compacting_backup
            || self.source.busy
            || self.self_updates.preparing
            || native_active
        {
            return Duration::from_millis(50);
        }
        let mut wait = Duration::from_secs(1).saturating_sub(self.last_process.elapsed());
        if !self.network_job {
            wait = wait.min(Duration::from_secs(5).saturating_sub(self.last_network.elapsed()));
        }
        if self.network.is_some() {
            wait = wait.min(Duration::from_secs(12).saturating_sub(self.last_verified.elapsed()));
        }
        wait
    }

    fn store(&mut self, update: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut next = self.settings.clone();
        update(&mut next);
        if let Err(error) = next.persist(&self.root) {
            self.fatal = true;
            self.disconnect("Settings persistence failed; networking disabled");
            return Err(error).context("Cannot persist safety state; restart after fixing storage");
        }
        self.settings = next;
        Ok(())
    }

    fn report(&mut self, error: anyhow::Error) {
        let detail = format!("{error:#}");
        if self.error.as_deref() != Some(&detail)
            && let Err(log_error) = self.audit.record(
                "error",
                None,
                None,
                self.settings.peer.as_ref().map(|p| p.public_key.as_str()),
                &detail,
            )
        {
            self.fatal = true;
            self.listener = None;
            self.discovery = None;
            self.disconnect("Audit storage failed; networking disabled");
            self.error = Some(format!("{detail}; AUDIT FAILURE: {log_error:#}"));
            return;
        }
        self.error = Some(detail);
    }

    fn input(&mut self, input: Input) -> Result<()> {
        ensure!(
            !self.layout_recovery
                || !matches!(&input, Input::Frame { .. } | Input::Command(_))
                || matches!(&input, Input::Command(Command::Shutdown)),
            "Finish game folder recovery before playing, transferring, or changing settings"
        );
        ensure!(
            !self.compacting_backup
                || !matches!(&input, Input::Command(command) if !matches!(command, Command::Shutdown | Command::CancelSource)),
            "{BACKUP_CLEANUP_WAIT}"
        );
        if matches!(
            &input,
            Input::SourceChecked { .. }
                | Input::SourceToolsReady { .. }
                | Input::SourceSdkReady { .. }
                | Input::SourceBuilt { .. }
        ) {
            self.source.progress.finish();
        }
        match input {
            Input::Command(command) => {
                ensure!(
                    !self.fatal || matches!(command, Command::Shutdown),
                    "Safety storage failed; only Quit is available"
                );
                self.command(command)
            }
            Input::Nx2ApplePreviewed {
                game,
                trigger,
                result,
            } => {
                let state = nx2apple::Status::new(self.settings.nx2apple_settings(game));
                self.native_channel(game.id())?.status.updating = state.recovery_pending;
                *self.nx2apple_state(game) = state;
                let preview = match result {
                    Ok(preview) => preview,
                    Err(error) => {
                        return Err(self.nx2apple_failure(game, trigger, error, "check failed"));
                    }
                };
                let state = self.nx2apple_state(game);
                ensure!(!state.recovery_pending, "{}", state.message);
                self.clear_nx2apple_auto_error(game);
                let send = trigger != nx2apple::Trigger::Review
                    && preview.can_send_without_choice(self.settings.nx2apple_settings(game));
                if preview.decision == sync_policy::Decision::Matching {
                    let base = preview.local.as_ref().map(|save| save.fingerprint.clone());
                    if self.settings.nx2apple_settings(game).base != base {
                        self.store(|settings| settings.nx2apple_settings_mut(game).base = base)?;
                    }
                }
                self.nx2apple_state(game).message = if preview.decision
                    == sync_policy::Decision::Conflict
                    && self.settings.nx2apple_settings(game).base.is_none()
                {
                    "First sync needs your choice. Choose the PC or NX2Apple save below; automatic sending starts only after a shared save is established.".into()
                } else if trigger != nx2apple::Trigger::Review
                    && preview.decision == sync_policy::Decision::Send
                    && !send
                {
                    "Automatic sending is paused because the cloud save no longer matches the shared copy. Review the saves and choose whether to send.".into()
                } else {
                    preview.message()
                };
                self.nx2apple_state(game).preview = Some(preview.clone());
                if send
                    && let Err(error) = self.begin_nx2apple(
                        game,
                        Some((preview, nx2apple::Direction::ToCloud)),
                        trigger,
                    )
                {
                    return Err(self.nx2apple_failure(
                        game,
                        trigger,
                        error,
                        "sending could not start",
                    ));
                }
                Ok(())
            }
            Input::Nx2AppleSynced {
                game,
                trigger,
                result,
            } => {
                let state = nx2apple::Status::new(self.settings.nx2apple_settings(game));
                self.native_channel(game.id())?.status.updating = state.recovery_pending;
                *self.nx2apple_state(game) = state;
                let outcome = match result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return Err(self.nx2apple_failure(
                            game,
                            trigger,
                            error,
                            "sync needs attention",
                        ));
                    }
                };
                let state = self.nx2apple_state(game);
                ensure!(!state.recovery_pending, "{}", state.message);
                self.clear_nx2apple_auto_error(game);
                let state = self.nx2apple_state(game);
                state.message = match outcome.direction {
                    nx2apple::Direction::ToCloud => if trigger == nx2apple::Trigger::Automatic {
                        "PC save automatically backed up and sent to NX2Apple. Local bytes are verified; iCloud upload and Apple download are not verified."
                    } else {
                        "NX2Apple save.dmsync published and byte-verified. Wait for iCloud upload and Apple download; choose the cloud save if NX2Apple reports a conflict."
                    }.into(),
                    nx2apple::Direction::ToGame => format!("{}'s complete account save received and byte-verified. The replaced save and journal are backed up.", game.name()),
                };
                self.store(|settings| {
                    settings.nx2apple_settings_mut(game).base = Some(outcome.base)
                })
                .context(
                    "Save bytes synchronized, but the NX2Apple common state could not be saved",
                )?;
                self.audit.record(
                    "nx2apple-save-synchronized",
                    outcome.backup.as_deref(),
                    None,
                    None,
                    if trigger == nx2apple::Trigger::Automatic {
                        "Automatic PC export with prior opt-in and an unchanged common cloud copy; destination bytes verified, remote iCloud delivery not verified"
                    } else {
                        "User requested a complete account replacement; destination bytes verified, remote iCloud delivery not verified"
                    },
                )?;
                self.native_channel(game.id())?.refresh().context(
                    "NX2Apple bytes synchronized, but the PC game channel needs verification",
                )
            }
            Input::Network(result) => {
                self.network_job = false;
                match result {
                    Ok(network) => {
                        self.last_verified = Instant::now();
                        let changed = self.network.as_ref().is_some_and(|old| {
                            old.fingerprint != network.fingerprint || old.address != network.address
                        });
                        if changed {
                            self.stop_network("Router or local address changed");
                        }
                        self.network = Some(network);
                        self.configure_sockets()
                    }
                    Err(error) => {
                        self.stop_network("LAN fingerprint could not be verified");
                        self.network = None;
                        Err(error)
                    }
                }
            }
            Input::Connected {
                id,
                session,
                expected,
                network,
            } => {
                self.connecting.store(false, Ordering::Release);
                ensure!(
                    !self.fatal && self.trusted_network(),
                    "Network is no longer trusted"
                );
                ensure!(
                    self.network
                        .as_ref()
                        .is_some_and(|n| n.fingerprint == network),
                    "Network changed during handshake"
                );
                ensure!(self.link.is_none(), "Another channel is already active");
                self.establish(id, *session, expected)
            }
            Input::ConnectFailed(reason) => {
                self.connecting.store(false, Ordering::Release);
                bail!("Secure connection failed: {reason}")
            }
            Input::Frame { id, event } => {
                if self.link.as_ref().is_some_and(|l| l.id == id) {
                    self.link.as_mut().context("Missing channel")?.last_seen = Instant::now();
                    self.event(event)?;
                }
                Ok(())
            }
            Input::Disconnected { id, reason } => {
                if self.link.as_ref().is_some_and(|l| l.id == id) {
                    let waiting_rvz = self
                        .outgoing_iso
                        .as_ref()
                        .is_some_and(|image| image.format == DiscFormat::Rvz && !image.started);
                    self.disconnect(&reason);
                    if waiting_rvz {
                        bail!(
                            "Peer disconnected before RVZ approval: {reason}. RVZ transfer requires support on both devices; update both managers. Play locks were preserved."
                        );
                    }
                    bail!("Peer disconnected: {reason}. Play locks were preserved.");
                }
                Ok(())
            }
            Input::Installed(result) => {
                self.install_busy = false;
                let installed = result?;
                let previous = self.settings.game_exe.clone();
                self.audit.record(
                    "dusklight-installed",
                    Some(&installed.executable),
                    Some(&installed.sha256),
                    None,
                    &installed.tag,
                )?;
                self.selected_release = Some(installed.tag.clone());
                if self.latest_release.as_ref().is_some_and(|release| {
                    release.tag != installed.tag || release.sha256 != installed.sha256
                }) {
                    self.latest_release = None;
                }
                self.store(|s| s.game_exe = Some(installed.executable))?;
                self.refresh_default_save()?;
                self.message = format!(
                    "Dusklight {} {}. Open Play in Twilight Sync to start safely. Saves, profile, and texture selection were preserved; nothing was launched.",
                    installed.tag,
                    if installed.reused {
                        "is already installed; managed files re-verified"
                    } else {
                        "installed and selected"
                    },
                );
                let replacement = self.settings.game_exe.clone();
                self.cleanup_replaced_install(
                    protocol::GameId::Dusklight,
                    previous.as_deref(),
                    replacement.as_deref(),
                    false,
                )?;
                Ok(())
            }
            Input::DesktopShortcutCreated(result) => {
                self.desktop_shortcut_busy = false;
                let path = result?;
                self.audit.record(
                    "app-desktop-shortcut",
                    Some(&path),
                    None,
                    None,
                    "Single app shortcut; unchanged receipt-owned game shortcuts retired",
                )?;
                self.message = format!(
                    "Twilight Sync desktop shortcut is ready: {}. Open all games from Play.",
                    path.display()
                );
                Ok(())
            }
            Input::ReleaseChecked { game, result } => {
                self.install_busy = false;
                let release = result?;
                let (event, name) = match game {
                    protocol::GameId::Dusklight => ("dusklight-release-checked", "Dusklight"),
                    protocol::GameId::Totk => ("totk-release-checked", "TotK Recomp"),
                    protocol::GameId::Triforce => {
                        bail!("Triforce uses source-build release checks")
                    }
                };
                self.audit
                    .record(event, None, Some(&release.sha256), None, &release.tag)?;
                self.message = format!(
                    "Latest official {name} release: {}. Install/update when both games are stopped.",
                    release.tag
                );
                match game {
                    protocol::GameId::Dusklight => {
                        self.selected_release = install::selected_release(
                            &self.root,
                            &install::default_directory(protocol::GameId::Dusklight)?,
                            self.settings.game_exe.as_deref(),
                        )?;
                        self.latest_release = Some(release);
                    }
                    protocol::GameId::Totk => self.latest_totk_release = Some(release),
                    protocol::GameId::Triforce => {
                        bail!("Triforce does not use a prebuilt game release")
                    }
                }
                Ok(())
            }
            Input::TotkUpdated(result) => {
                self.install_busy = false;
                self.totk.status.updating = false;
                let previous = self.totk.status.executable.clone();
                let refresh = self.totk.refresh();
                let updated = result?;
                refresh?;
                if updated.fresh {
                    self.totk.activate_verified_executable(
                        &updated.executable,
                        updated.expected_save.as_deref(),
                    )?;
                }
                self.audit.record(
                    if updated.fresh {
                        "totk-installed"
                    } else {
                        "totk-updated"
                    },
                    Some(&updated.executable),
                    Some(&updated.sha256),
                    None,
                    &format!("{}; installer log: {}", updated.tag, updated.log.display()),
                )?;
                if self.latest_totk_release.as_ref().is_some_and(|release| {
                    release.tag != updated.tag || release.sha256 != updated.sha256
                }) {
                    self.latest_totk_release = None;
                }
                self.message = format!(
                    "TotK Recomp {} {}. Committed saves were verified unchanged. Installer log: {}",
                    updated.tag,
                    if updated.fresh {
                        "installed automatically and selected"
                    } else {
                        "updated in place"
                    },
                    updated.log.display()
                );
                self.totk.status.message = self.message.clone();
                self.post_update_due = true;
                if updated.fresh {
                    self.cleanup_replaced_install(
                        protocol::GameId::Totk,
                        previous.as_deref(),
                        Some(&updated.executable),
                        false,
                    )?;
                }
                Ok(())
            }
            Input::SourceChecked { game, result } => {
                self.install_busy = false;
                self.source.busy = false;
                ensure!(
                    self.source.game == Some(game),
                    "Unexpected source-check result"
                );
                match result {
                    Ok((plan, prerequisites)) => {
                        self.audit.record(
                            "source-revision-checked",
                            None,
                            None,
                            None,
                            &format!("{game:?} {} {}", plan.tag, plan.commit),
                        )?;
                        self.source.message = format!(
                            "Source {} is ready to review. Building requires explicit approval.",
                            plan.tag
                        );
                        self.source.plan = Some(plan);
                        self.source.prerequisites = prerequisites;
                        self.source.error = None;
                        Ok(())
                    }
                    Err(error) => {
                        self.source.plan = None;
                        self.source.error = Some(format!("{error:#}"));
                        Err(error)
                    }
                }
            }
            Input::SourceProgress { game, update } => {
                ensure!(
                    self.source.busy && self.source.game == Some(game),
                    "Unexpected source-build progress"
                );
                self.source.message = self.source.progress.apply(update);
                Ok(())
            }
            Input::SourceToolsReady { game, result } => {
                self.install_busy = false;
                self.source.busy = false;
                ensure!(
                    self.source.game == Some(game),
                    "Unexpected build-tool result"
                );
                match result {
                    Ok(()) => {
                        self.source.prerequisites = source_build::prerequisites(game)?;
                        self.source.message = "Official tool archives verified and cached. Any missing manual SDK prerequisites are listed below.".into();
                        self.source.error = None;
                        Ok(())
                    }
                    Err(error) if source_build::is_cancelled(&error) => {
                        self.source.message = source_build::Cancelled.to_string();
                        self.source.error = None;
                        Ok(())
                    }
                    Err(error) => {
                        self.source.error = Some(format!("{error:#}"));
                        Err(error)
                    }
                }
            }
            Input::SourceSdkReady {
                game,
                setup,
                result,
            } => {
                self.install_busy = false;
                self.source.busy = false;
                self.source.sdk_setup = None;
                ensure!(
                    self.source.game == Some(game),
                    "Unexpected SDK setup result"
                );
                let result = result.and_then(|(outcome, prerequisites)| {
                        self.source.prerequisites = prerequisites;
                        if outcome.reboot_required {
                            return Ok(outcome);
                        }
                        ensure!(self.source.prerequisites.iter().any(|item| item.setup == Some(setup) && item.ready),
                            "SDK installer finished, but the required tools were not found yet. Complete any installer/reboot prompts and recheck prerequisites.");
                        Ok(outcome)
                    });
                match result {
                    Ok(outcome) => {
                        self.source.error = None;
                        self.source.message = if outcome.reboot_required {
                            "SDK setup finished. Restart Windows to complete installation, then check source & tools again before building."
                        } else {
                            "SDK setup completed and prerequisites were rechecked. Continue with the next missing dependency or the source build."
                        }.into();
                        Ok(())
                    }
                    Err(error) => {
                        self.source.error = Some(format!("{error:#}"));
                        Err(error)
                    }
                }
            }
            Input::SourceBuilt { game, result } => {
                self.install_busy = false;
                self.source.busy = false;
                self.source.building = false;
                ensure!(
                    self.source.game == Some(game),
                    "Unexpected source-build result"
                );
                match result {
                    Ok(built) => {
                        self.source.built = Some(built.clone());
                        self.source.completion =
                            Some(source_build::Completion::NeedsActivation(game));
                        if self.peer_play_active() {
                            self.source.error = None;
                            self.source.message = format!(
                                "{} built from commit {}. Waiting for the paired PC's play session to finish; the existing installation stays selected. Use completed build after both PCs are idle and saves are synced.",
                                built.tag,
                                &built.commit[..12],
                            );
                            self.message = self.source.message.clone();
                            self.audit.record(
                                "source-build-awaiting-peer",
                                Some(&built.executable),
                                Some(&built.sha256),
                                None,
                                &self.source.message,
                            )?;
                            return Ok(());
                        }
                        match self.activate_source(&built) {
                            Ok(()) => {
                                self.source.completion =
                                    Some(source_build::Completion::Ready(game));
                                self.source.error = None;
                                self.source.message = format!(
                                    "{} built from commit {} and selected. Previous user data was preserved; normal gameplay was not started.",
                                    built.tag,
                                    &built.commit[..12]
                                );
                                self.message = self.source.message.clone();
                                if self.compacting_backup {
                                    self.note_backup_cleanup();
                                }
                                Ok(())
                            }
                            Err(error) => {
                                self.source.error = Some(format!(
                                    "Build files are ready at {}, but activation needs attention: {error:#}",
                                    built.directory.display()
                                ));
                                Err(error)
                            }
                        }
                    }
                    Err(error) if source_build::is_cancelled(&error) => {
                        self.source.message = source_build::Cancelled.to_string();
                        self.source.error = None;
                        self.audit.record(
                            "source-build-cancelled",
                            None,
                            None,
                            None,
                            &format!("{game:?}: previous installation retained"),
                        )?;
                        Ok(())
                    }
                    Err(error) => {
                        self.source.error = Some(format!("{error:#}"));
                        Err(error)
                    }
                }
            }
            Input::SourceBackupCleaned { directory, result } => {
                ensure!(
                    self.compacting_backup,
                    "Unexpected source-backup cleanup result"
                );
                self.compacting_backup = false;
                self.install_busy = false;
                self.source.busy = false;
                self.source.progress.finish();
                self.post_update_due = true;
                if self.error.as_deref() == Some(BACKUP_CLEANUP_WAIT) {
                    self.error = None;
                }
                let (event, detail, failed) = match result {
                    Ok(detail) => ("source-backup-cleanup", detail, false),
                    Err(error) if source_build::is_cancelled(&error) => (
                        "source-backup-cleanup-cancelled",
                        BACKUP_CLEANUP_CANCELLED.into(),
                        false,
                    ),
                    Err(error) => (
                        "source-backup-cleanup-stopped",
                        format!(
                            "The new game stays installed. Old-file cleanup stopped: {error:#}"
                        ),
                        true,
                    ),
                };
                self.message = detail.clone();
                self.source.message = detail.clone();
                if failed {
                    self.source.error = Some(detail.clone());
                }
                self.audit
                    .record(event, Some(&directory), None, None, &detail)?;
                ensure!(!failed, "{detail}");
                Ok(())
            }
            Input::PostUpdated(result) => {
                ensure!(self.post_updating, "Unexpected post-update result");
                self.post_updating = false;
                self.install_busy = false;
                let outcome = result.unwrap_or_else(|error| post_update::Outcome {
                    summary: String::new(),
                    failures: vec![format!("{error:#}")],
                    interrupted: false,
                });
                // Resumes once the game that started has closed.
                self.post_update_due |= outcome.interrupted;
                let detail = if outcome.failures.is_empty() {
                    outcome.summary
                } else {
                    format!(
                        "{} Not finished: {}",
                        outcome.summary,
                        outcome.failures.join("; ")
                    )
                    .trim_start()
                    .to_owned()
                };
                if !detail.is_empty() {
                    self.message = detail.clone();
                }
                self.audit.record(
                    if outcome.failures.is_empty() {
                        "post-update"
                    } else {
                        "post-update-incomplete"
                    },
                    None,
                    None,
                    None,
                    &detail,
                )?;
                ensure!(outcome.failures.is_empty(), "{detail}");
                Ok(())
            }
            Input::SelfUpdateChecked(result) => {
                self.self_updates.checking = false;
                self.self_updates.checked_at = Some(time::OffsetDateTime::now_utc().to_string());
                match result {
                    Ok(release) => {
                        self.audit.record(
                            "app-update-checked",
                            None,
                            Some(&release.sha256),
                            None,
                            &release.tag,
                        )?;
                        self.self_updates.error = None;
                        self.self_updates.message = if release.update_available {
                            format!(
                                "Twilight Sync {} is available. Update from Settings or the tray.",
                                release.tag
                            )
                        } else {
                            format!(
                                "Running Twilight Sync {}; latest published release is {}.",
                                env!("CARGO_PKG_VERSION"),
                                release.tag
                            )
                        };
                        self.self_updates.latest = Some(release);
                    }
                    Err(error) => {
                        let detail = format!("Cannot check Twilight Sync updates: {error:#}");
                        self.audit
                            .record("app-update-check-failed", None, None, None, &detail)?;
                        self.self_updates.latest = None;
                        self.self_updates.error = Some(detail);
                        self.self_updates.message = "Update status is unknown. LAN syncing is not affected; retry the check when connected.".into();
                    }
                }
                Ok(())
            }
            Input::SelfUpdatePrepared(result) => {
                self.self_updates.preparing = false;
                let prepared = match result {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        self.self_updates.error = Some(format!("{error:#}"));
                        self.self_updates.message =
                            "Update preparation failed. The current app remains running.".into();
                        return Err(error);
                    }
                };
                let safe = (|| -> Result<()> {
                    self.require_self_update_idle()?;
                    self.audit.record("app-update-handoff", None, None, None, "Verified helper acknowledged readiness; clean shutdown requested. Persistent state is unchanged")?;
                    Ok(())
                })();
                if let Err(error) = safe {
                    self.self_updates.error = Some(format!("Update deferred: {error:#}"));
                    self.self_updates.message = "A local operation began during preparation. Retry the update when this PC is ready.".into();
                    self.self_updates.preparing = true;
                    let sender = self.sender.clone();
                    thread::spawn(move || {
                        if sender
                            .send(Input::SelfUpdateCancelled(prepared.cancel()))
                            .is_err()
                        {
                            eprintln!("Cannot deliver self-update cancellation result");
                        }
                    });
                } else {
                    drop(prepared);
                    self.self_updates.message =
                        "Restarting to install the verified update...".into();
                    self.shutdown = true;
                }
                Ok(())
            }
            Input::SelfUpdateCancelled(result) => {
                self.self_updates.preparing = false;
                if let Err(error) = result {
                    self.self_updates.error = Some(format!("{error:#}"));
                    return Err(error);
                }
                self.audit.record(
                    "app-update-cancelled",
                    None,
                    None,
                    None,
                    "Current app and game were not terminated",
                )?;
                Ok(())
            }
            Input::TextureProgress { files, bytes } => {
                if self.texture_busy {
                    self.texture_state.notice = format!(
                        "Importing {files} textures ({:.1} MiB)...",
                        bytes as f64 / 1_048_576.0
                    );
                }
                Ok(())
            }
            Input::TextureStatus {
                message,
                cancellable,
            } => {
                if self.texture_busy {
                    self.texture_state.notice = message;
                    self.texture_state.cancellable = cancellable;
                }
                Ok(())
            }
            Input::TextureDone(result) => {
                self.texture_busy = false;
                let refresh = self.reload_textures();
                let outcome = match result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        if let Err(refresh) = refresh {
                            return Err(error)
                                .context(format!("Texture state also needs review: {refresh:#}"));
                        }
                        return Err(error);
                    }
                };
                refresh?;
                match outcome {
                    TextureOutcome::Installed { pack, activation } => {
                        self.audit.record(
                            "texture-pack-imported",
                            None,
                            Some(&pack.id),
                            None,
                            &format!(
                                "{} {}; {} images; {} entries not selected by native texture rules",
                                pack.source, pack.version, pack.files, pack.skipped
                            ),
                        )?;
                        self.audit.record(
                            "texture-pack-switched",
                            self.settings.texture_profile.as_deref(),
                            activation.active.as_deref(),
                            None,
                            "Texture pack installed and activated in the detected profile",
                        )?;
                        self.texture_state.notice = format!(
                            "{} {} installed and active: {} textures. Changes apply on the next game launch.",
                            textures::catalog(&pack.source)?.name,
                            pack.version,
                            pack.files
                        );
                    }
                    TextureOutcome::Activated(activation) => {
                        self.audit.record(
                            "texture-pack-switched",
                            self.settings.texture_profile.as_deref(),
                            activation.active.as_deref(),
                            None,
                            &format!(
                                "{} files copied instead of linked; preserved directories: {:?}",
                                activation.copied_files, activation.preserved
                            ),
                        )?;
                        self.texture_state.notice = format!(
                            "Texture selection applied for the next Dusklight launch. {} files needed copies; {} original/modified directories preserved.",
                            activation.copied_files,
                            activation.preserved.len()
                        );
                    }
                    TextureOutcome::Recovered(paths) => {
                        self.audit.record(
                            "texture-switch-recovered",
                            self.settings.texture_profile.as_deref(),
                            None,
                            None,
                            &format!("Preserved {} modified directories", paths.len()),
                        )?;
                        self.texture_state.notice = "Interrupted switch recovered. Previous textures and configuration restored.".into();
                    }
                }
                Ok(())
            }
            Input::IsoPrepared { id, path, result } => {
                self.iso_preparing = false;
                ensure!(
                    self.link.as_ref().is_some_and(|l| l.id == id && l.ready),
                    "Peer changed during disc verification"
                );
                let verified = match result {
                    Ok(verified) => verified,
                    Err(error) => {
                        self.transfer.clear();
                        return Err(error).context("File verification failed before any offer");
                    }
                };
                self.require_idle()?;
                if let DiscFormat::Game(kind) = verified.format {
                    self.require_file_transfer_idle(kind)?;
                }
                let transfer_id = token();
                let event = match verified.format {
                    DiscFormat::Iso => Event::IsoOffer {
                        id: transfer_id.clone(),
                        hash: verified.sha256.clone(),
                        size: verified.size,
                    },
                    DiscFormat::Rvz => Event::RvzOffer {
                        id: transfer_id.clone(),
                        hash: verified.sha256.clone(),
                        size: verified.size,
                    },
                    DiscFormat::Game(kind) => {
                        ensure!(
                            self.game_files_supported(),
                            "Update both PCs before transferring game files"
                        );
                        ensure!(
                            self.game_file_permissions.allows(kind),
                            "Game-file transfer permission was revoked"
                        );
                        Event::GameFileOffer {
                            id: transfer_id.clone(),
                            hash: verified.sha256.clone(),
                            size: verified.size,
                            kind,
                        }
                    }
                };
                self.send(&event)?;
                self.outgoing_iso = Some(OutgoingIso {
                    id: transfer_id,
                    path,
                    hash: verified.sha256,
                    size: verified.size,
                    format: verified.format,
                    started: false,
                    sent: false,
                    deadline: Instant::now() + Duration::from_secs(120),
                });
                self.transfer = format!(
                    "Verified {}; waiting for approval on the other device",
                    verified.format.label()
                );
                Ok(())
            }
            Input::IsoVerified {
                channel,
                pending,
                result,
            } => {
                let current = self
                    .iso_verifying
                    .as_ref()
                    .is_some_and(|job| job.channel == channel && job.id == pending.id)
                    && self
                        .link
                        .as_ref()
                        .is_some_and(|link| link.id == channel && link.ready);
                if !current {
                    self.audit.record(
                        "disc-verification-discarded", Some(&pending.destination), Some(&pending.hash),
                        None, "Verification completed after cancellation or a channel change; staging discarded",
                    )?;
                    return Ok(());
                }
                self.iso_verifying = None;
                let validation = result.and_then(|verified| {
                    ensure!(
                        DiscFormat::from(verified.format) == pending.format
                            && verified.size == pending.size
                            && verified.sha256 == pending.hash,
                        "Verified RVZ differs from the approved transfer"
                    );
                    Ok(())
                });
                if let Err(error) = validation {
                    self.transfer.clear();
                    self.send(&Event::Error {
                        message: "RVZ validation failed; the receiver did not commit the image"
                            .into(),
                    })?;
                    return Err(error).context("Received RVZ was rejected");
                }
                if let Err(error) = self.commit_disc(*pending) {
                    self.disconnect("Disc commit could not complete; check the receiver log");
                    return Err(error);
                }
                Ok(())
            }
            Input::IsoSent { id, result } => {
                if self.link.as_ref().is_some_and(|l| l.id == id) {
                    if let Err(error) = result {
                        self.disconnect(
                            "Disc sender failed; receiver must discard its staged image",
                        );
                        return Err(error);
                    }
                    if let Some(outgoing) = &mut self.outgoing_iso {
                        outgoing.sent = true;
                        outgoing.deadline = Instant::now()
                            + if outgoing.format == DiscFormat::Rvz {
                                disc::VERIFY_TIMEOUT + Duration::from_secs(60)
                            } else {
                                Duration::from_secs(60)
                            };
                        self.transfer =
                            "Disc image sent; waiting for the receiver's verified commit".into();
                    }
                }
                Ok(())
            }
        }
    }

    fn trusted_network(&self) -> bool {
        !self.fatal
            && self.last_verified.elapsed() <= Duration::from_secs(12)
            && self
                .network
                .as_ref()
                .is_some_and(|n| self.settings.network.as_deref() == Some(n.fingerprint.as_str()))
    }

    fn pairing_open(&self) -> bool {
        self.pairing_until
            .is_some_and(|until| until > Instant::now())
            && self.settings.peer.is_none()
    }

    fn ready(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.ready)
    }

    fn game_channels_ready(&self) -> bool {
        self.ready() && self.link.as_ref().is_some_and(|link| link.game_channels)
    }

    fn native_supported(&self, game: protocol::GameId) -> bool {
        match game {
            protocol::GameId::Totk => self.game_channels_ready(),
            protocol::GameId::Triforce => {
                self.ready()
                    && self
                        .link
                        .as_ref()
                        .is_some_and(|link| link.triforce_channels)
            }
            protocol::GameId::Dusklight => false,
        }
    }

    fn native_channel(&mut self, game: protocol::GameId) -> Result<&mut totk::Channel> {
        match game {
            protocol::GameId::Totk => Ok(&mut self.totk),
            protocol::GameId::Triforce => Ok(&mut self.triforce),
            protocol::GameId::Dusklight => bail!("Dusklight uses its own save channel"),
        }
    }

    fn begin_game_release_check(&mut self, game: protocol::GameId) -> Result<()> {
        ensure!(
            !self.install_busy && !self.texture_busy && !self.self_updates.preparing,
            "A management operation is already running"
        );
        let (event, name) = match game {
            protocol::GameId::Dusklight => ("dusklight-update-check-requested", "Dusklight"),
            protocol::GameId::Totk => ("totk-update-check-requested", "TotK Recomp"),
            protocol::GameId::Triforce => bail!("Use Triforce's source-build release check"),
        };
        self.audit.record(
            event,
            None,
            None,
            None,
            "Explicit official GitHub metadata request",
        )?;
        self.install_busy = true;
        self.message = format!("Checking the latest official {name} release...");
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = match game {
                protocol::GameId::Dusklight => install::latest_release(),
                protocol::GameId::Totk => install::latest_totk_release(),
                protocol::GameId::Triforce => Err(anyhow::anyhow!(
                    "Triforce does not use a prebuilt game release"
                )),
            };
            if sender.send(Input::ReleaseChecked { game, result }).is_err() {
                eprintln!("Twilight Sync stopped during the release check");
            }
        });
        Ok(())
    }

    fn require_self_update_idle(&mut self) -> Result<()> {
        self.game_running = self.process.game_running();
        ensure!(
            !self.game_running,
            "Close Dusklight on this PC before updating Twilight Sync"
        );
        ensure!(
            !self.install_busy && !self.texture_busy && !self.self_updates.preparing,
            "Finish the current installation, texture operation, or app update"
        );
        self.totk.require_manager_restart_idle()?;
        self.triforce.require_manager_restart_idle()?;
        ensure!(
            self.no_transfer()
                && self.child.is_none()
                && self.launch_pending.is_none()
                && self.pending_recovery.is_none()
                && self.requested_recovery.is_none(),
            "Finish gameplay and transfers before updating"
        );
        Ok(())
    }

    fn peer_key(&self) -> Result<String> {
        Ok(self
            .link
            .as_ref()
            .context("No secure peer channel")?
            .key
            .clone())
    }

    fn require_idle(&self) -> Result<()> {
        ensure!(
            !self.install_busy && !self.texture_busy && !self.self_updates.preparing,
            "Wait for the current installation, update, or texture operation"
        );
        ensure!(
            !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
            "Stop Dusklight on both devices first"
        );
        ensure!(
            self.settings.play_lock.is_none()
                && self.remote.as_ref().is_none_or(|r| r.lock.is_none()),
            "An exclusive-play lock is held"
        );
        Ok(())
    }

    fn no_transfer(&self) -> bool {
        !self.nx2apple_busy()
            && self.pending_save.is_none()
            && self.sent_save.is_none()
            && self.iso_offer.is_none()
            && self.incoming_iso.is_none()
            && self.outgoing_iso.is_none()
            && !self.iso_preparing
            && self.iso_verifying.is_none()
    }

    fn install_texture(
        &mut self,
        source: String,
        version: String,
        path: PathBuf,
        preserve_unmanaged: bool,
    ) -> Result<()> {
        self.game_running = self.process.game_running();
        self.require_idle()?;
        ensure!(
            self.no_transfer(),
            "Finish pending transfers before installing textures"
        );
        textures::catalog(&source)?;
        ensure!(
            self.settings.game_exe.is_some(),
            "Locate or install Dusklight before installing its textures"
        );
        self.reload_textures()?;
        let profile = self
            .settings
            .texture_profile
            .clone()
            .context("Automatic Dusklight profile detection is not ready")?;
        self.audit.record(
            "texture-install-requested",
            Some(&path),
            None,
            None,
            &format!("{source}; user approved authorized texture installation"),
        )?;
        self.texture_busy = true;
        self.texture_cancel = Arc::new(AtomicBool::new(false));
        self.texture_state.cancellable = true;
        self.texture_state.notice = "Preparing texture installation...".into();
        let cancel = self.texture_cancel.clone();
        let root = self.root.clone();
        let default_profile = self.default_profile.clone();
        let executable = self.settings.game_exe.clone();
        let view = self.view.clone();
        let sender = self.sender.clone();
        thread::spawn(move || {
            let status = |message: String, cancellable: bool| -> Result<()> {
                sender
                    .send(Input::TextureStatus {
                        message,
                        cancellable,
                    })
                    .map_err(|_| anyhow::anyhow!("Texture manager stopped during installation"))
            };
            let check_idle = || -> Result<()> {
                texture_profile_stopped(&view, &default_profile, executable.as_deref(), &profile)
            };
            let result = (|| -> Result<TextureOutcome> {
                status("Installing the validated texture selection using Dusklight's own priority rules...".into(), true)?;
                let mut reported = 0;
                let pack = textures::import_cancellable(
                    &root,
                    &source,
                    &version,
                    &path,
                    cancel.clone(),
                    |files, bytes| {
                        if files >= reported + 20 {
                            reported = files;
                            if let Err(error) = sender.send(Input::TextureProgress { files, bytes })
                            {
                                eprintln!("Cannot deliver texture progress: {error}");
                                cancel.store(true, Ordering::Release);
                            }
                        }
                    },
                )?;
                ensure!(
                    !cancel.load(Ordering::Acquire),
                    "Texture pack is installed; activation was cancelled"
                );
                status(
                    "Applying textures to the detected Dusklight profile...".into(),
                    false,
                )?;
                textures::prepare_profile(&profile, check_idle)
                    .context("Texture pack is installed, but profile setup could not complete")?;
                let activation = textures::activate(
                    &root,
                    &profile,
                    Some(&pack.id),
                    preserve_unmanaged,
                    check_idle,
                )
                .context("Texture pack is installed, but activation could not complete")?;
                Ok(TextureOutcome::Installed { pack, activation })
            })();
            if sender.send(Input::TextureDone(result)).is_err() {
                eprintln!("Twilight Sync stopped before texture installation completed");
            }
        });
        Ok(())
    }

    fn source_paths(&self, game: protocol::GameId) -> (Option<PathBuf>, Option<PathBuf>) {
        match game {
            protocol::GameId::Dusklight => (
                self.settings
                    .game_exe
                    .as_ref()
                    .and_then(|path| path.parent())
                    .map(Path::to_path_buf),
                self.settings.game_exe.clone(),
            ),
            protocol::GameId::Totk => (
                self.totk.status.install_path.clone(),
                self.totk.status.executable.clone(),
            ),
            protocol::GameId::Triforce => (
                self.triforce.status.install_path.clone(),
                self.triforce.status.executable.clone(),
            ),
        }
    }

    fn require_source_idle(&mut self) -> Result<()> {
        self.require_oot_switch_idle()
    }

    fn require_source_compilation_idle(&mut self) -> Result<()> {
        self.game_running = self.process.game_running();
        ensure!(
            !self.game_running,
            "Close Dusklight on this PC before building"
        );
        ensure!(
            self.no_transfer()
                && self.launch_pending.is_none()
                && self.child.is_none()
                && self.pending_recovery.is_none()
                && self.requested_recovery.is_none(),
            "Finish local transfers, play sessions and recovery before building"
        );
        let peer = self
            .settings
            .peer
            .as_ref()
            .map(|peer| peer.public_key.clone());
        let peer = peer.as_deref();
        ensure!(
            self.settings
                .play_lock
                .as_ref()
                .is_none_or(|lock| Some(lock.owner.as_str()) == peer)
                && self.remote.as_ref().is_none_or(|remote| {
                    remote
                        .lock
                        .as_ref()
                        .is_none_or(|lock| Some(lock.owner.as_str()) == peer)
                }),
            "Finish or recover this PC's play reservation before building"
        );
        self.totk.require_compilation_idle(peer)?;
        self.triforce.require_compilation_idle(peer)
    }

    fn peer_play_active(&self) -> bool {
        let peer = self
            .settings
            .peer
            .as_ref()
            .map(|peer| peer.public_key.as_str());
        let peer_lock = |lock: &PlayLock| Some(lock.owner.as_str()) == peer;
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.game || remote.lock.as_ref().is_some_and(peer_lock))
            || self.settings.play_lock.as_ref().is_some_and(peer_lock)
            || [&self.totk.status, &self.triforce.status]
                .iter()
                .any(|state| {
                    state.remote_running
                        || state.lock.as_ref().is_some_and(peer_lock)
                        || state.remote_lock.as_ref().is_some_and(peer_lock)
                })
    }

    fn require_oot_switch_idle(&mut self) -> Result<()> {
        self.game_running = self.process.game_running();
        self.require_idle()?;
        ensure!(
            self.no_transfer()
                && self.launch_pending.is_none()
                && self.child.is_none()
                && self.pending_recovery.is_none()
                && self.requested_recovery.is_none(),
            "Finish pending transfers, play sessions and recovery before building"
        );
        self.totk.require_installation_idle()?;
        self.triforce.require_oot_switch_idle()
    }

    fn begin_source_operation(&mut self, game: protocol::GameId, building: bool) -> Result<()> {
        if game == protocol::GameId::Triforce {
            self.source
                .preferences
                .triforce
                .oot_project
                .require_enabled()?;
        }
        ensure!(
            self.source.preferences_valid,
            "Reset invalid source-build preferences before continuing"
        );
        ensure!(
            !self.install_busy
                && !self.texture_busy
                && !self.self_updates.preparing
                && !self.source.busy
                && !self.nx2apple_busy(),
            "Finish the current management operation before continuing"
        );
        if building {
            self.require_source_compilation_idle()?;
        }
        self.audit.record(
            "source-operation-approved",
            None,
            None,
            None,
            &format!(
                "{game:?}: {}",
                if building {
                    "explicit source/build-script execution approval"
                } else {
                    "explicit source metadata/official-tool download approval"
                }
            ),
        )?;
        self.source_cancel = Arc::new(AtomicBool::new(false));
        self.source.game = Some(game);
        self.source.busy = true;
        self.source.building = building;
        self.source.progress.start();
        self.source.completion = None;
        self.source.sdk_setup = None;
        self.source.error = None;
        self.install_busy = true;
        Ok(())
    }

    fn activate_source(&mut self, built: &source_build::Built) -> Result<()> {
        self.require_source_idle()?;
        if built.game == protocol::GameId::Triforce {
            source_build::OotProject::from_executable(&built.executable)?.require_enabled()?;
            ensure!(
                source_build::OotProject::from_executable(&built.executable)?
                    == self.source.preferences.triforce.oot_project,
                "Select the matching OOT project before activating this build"
            );
        }
        let (previous, executable) = self.source_paths(built.game);
        source_build::verify_activation(built, previous.as_deref(), executable.as_deref())?;
        let rebuild_source = built.source.as_ref().map_or_else(String::new, |path| {
            format!("; rebuild source {}", path.display())
        });
        self.audit.record(
            "source-build-verified",
            Some(&built.executable),
            Some(&built.sha256),
            None,
            &format!(
                "{} {}{rebuild_source}; log {}",
                built.tag,
                built.commit,
                built.log.display()
            ),
        )?;
        match built.game {
            protocol::GameId::Dusklight => {
                let base = if built.expected_save.is_some() {
                    self.settings.sync_base.clone()
                } else {
                    None
                };
                self.store(|settings| settings.game_exe = Some(built.executable.clone()))?;
                self.refresh_default_save()?;
                self.store(|settings| settings.sync_base = base)?;
                self.selected_release =
                    Some(format!("{} (source {})", built.tag, &built.commit[..12]));
            }
            game => self
                .native_channel(game)?
                .activate_verified_executable(&built.executable, built.expected_save.as_deref())?,
        }
        if built.game == protocol::GameId::Triforce {
            let mut preferences = self.source.preferences.clone();
            preferences.remember_oot(preferences.triforce.oot_project, built.directory.clone());
            preferences.persist(&self.root)?;
            self.source.preferences = preferences;
        }
        if self.ready() {
            self.send_state()?;
        }
        self.cleanup_replaced_install(
            built.game,
            executable.as_deref(),
            Some(&built.executable),
            true,
        )?;
        Ok(())
    }

    // Dusklight's own settings files, which can name game folders; a folder move rewrites them too.
    fn dusklight_metadata(&self, directory: Option<&Path>) -> Vec<PathBuf> {
        let mut metadata = Vec::new();
        if let Some(directory) = directory {
            metadata.push(directory.join("data_location.json"));
        }
        metadata.push(self.default_profile.join("data_location.json"));
        if let Some(directory) = self.default_profile.parent() {
            metadata.push(directory.join("Dusk").join("data_location.json"));
        }
        if let Some(profile) = &self.save_profile {
            metadata.push(profile.join("config.json"));
        }
        metadata
    }

    fn cleanup_replaced_install(
        &mut self,
        game: protocol::GameId,
        previous: Option<&Path>,
        replacement: Option<&Path>,
        source: bool,
    ) -> Result<()> {
        let Some(replacement) = replacement else {
            return Ok(());
        };
        let managed = match game {
            protocol::GameId::Triforce => source_build::OotProject::from_executable(replacement)
                .and_then(|project| project.directory()),
            _ => install::default_directory(game),
        };
        let managed = managed?;
        let metadata = if game == protocol::GameId::Dusklight {
            self.dusklight_metadata(replacement.parent())
        } else {
            Vec::new()
        };
        let backup = previous.and_then(|previous| {
            game_layout::SourceBackup::previous(
                &self.root,
                &managed,
                game,
                previous,
                replacement,
                metadata.clone(),
            )
        });
        if source || backup.is_some() {
            let directory = if source {
                managed.clone()
            } else {
                backup
                    .as_ref()
                    .map(|backup| backup.directory.clone())
                    .unwrap_or_else(|| managed.clone())
            };
            let replacement = replacement.to_path_buf();
            self.start_backup_cleanup(game, directory, move |root, progress| {
                let mut results = Vec::new();
                if let Some(backup) = &backup {
                    if !source {
                        return backup.compact_with_progress(root, progress);
                    }
                    results.push(
                        backup
                            .compact_with_progress(root, progress)
                            .with_context(|| format!("Retiring {}", backup.directory.display()))?,
                    );
                }
                if source {
                    results.extend(
                        game_layout::SourceBackup::compact_source_siblings_with_progress(
                            root,
                            &managed,
                            game,
                            &replacement,
                            backup.as_ref().map(|backup| backup.directory.as_path()),
                            &metadata,
                            progress,
                        )?,
                    );
                    game_layout::SourceBackup::require_no_extra_source_versions(
                        &managed,
                        replacement.parent(),
                    )?;
                }
                if results.is_empty() {
                    Ok("No superseded managed installations needed cleanup.".into())
                } else {
                    Ok(results.join(" "))
                }
            })?;
        }
        Ok(())
    }

    fn nx2apple_state(&mut self, game: nx2apple::Game) -> &mut nx2apple::Status {
        match game {
            nx2apple::Game::Longshot => &mut self.nx2apple,
            nx2apple::Game::Totk => &mut self.nx2apple_totk,
        }
    }

    fn nx2apple_busy(&self) -> bool {
        self.nx2apple.busy || self.nx2apple_totk.busy
    }

    fn nx2apple_operations_idle(&self) -> bool {
        !self.fatal
            && !self.nx2apple_busy()
            && !self.install_busy
            && !self.source.busy
            && !self.texture_busy
            && !self.self_updates.preparing
            && !self.post_updating
            && !self.compacting_backup
    }

    fn nx2apple_failure(
        &mut self,
        game: nx2apple::Game,
        trigger: nx2apple::Trigger,
        error: anyhow::Error,
        detail: &str,
    ) -> anyhow::Error {
        let error = error.context(format!("{} NX2Apple {detail}", game.name()));
        let message = format!("{error:#}");
        self.nx2apple_state(game).message = message.clone();
        if trigger == nx2apple::Trigger::Automatic {
            self.nx2apple_auto[game.index()].failed(Instant::now(), message);
        }
        error
    }

    fn clear_nx2apple_auto_error(&mut self, game: nx2apple::Game) {
        if let Some(previous) = self.nx2apple_auto[game.index()].last_error.take()
            && self.error.as_deref() == Some(&previous)
        {
            self.error = None;
        }
    }

    fn nx2apple_tick(&mut self, now: Instant) -> Result<()> {
        if !self.nx2apple_operations_idle() {
            return Ok(());
        }
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let native = match game {
                nx2apple::Game::Longshot => &self.triforce.status,
                nx2apple::Game::Totk => &self.totk.status,
            };
            let ready = self.nx2apple_auto[game.index()].ready(
                self.settings.nx2apple_settings(game),
                native,
                now,
            );
            match ready {
                Ok(false) => continue,
                Ok(true) => {
                    if let Err(error) =
                        self.begin_nx2apple(game, None, nx2apple::Trigger::Automatic)
                    {
                        return Err(self.nx2apple_failure(
                            game,
                            nx2apple::Trigger::Automatic,
                            error,
                            "automatic check could not start",
                        ));
                    }
                    break;
                }
                Err(error) => {
                    return Err(self.nx2apple_failure(
                        game,
                        nx2apple::Trigger::Automatic,
                        error,
                        "automatic check failed",
                    ));
                }
            }
        }
        Ok(())
    }

    fn automatic_nx2apple_settings(&mut self, game: nx2apple::Game) -> Result<nx2apple::Settings> {
        let channel = self.native_channel(game.id())?;
        let game_dir = game
            .native()
            .installation(&channel.executable()?)
            .with_context(|| {
                format!(
                    "Install or locate {} in Game setup before connecting its iCloud saves",
                    game.name()
                )
            })?;
        let user_dir = channel.profile()?;
        let backup_dir = self.root.join("nx2apple-backups").join(match game {
            nx2apple::Game::Longshot => "longshot",
            nx2apple::Game::Totk => "totk",
        });
        let mut settings = self.settings.nx2apple_settings(game).clone();
        if settings.game_dir.as_ref() != Some(&game_dir)
            || settings.user_dir.as_ref() != Some(&user_dir)
            || settings.backup_dir.as_ref() != Some(&backup_dir)
        {
            settings.base = None;
        }
        settings.game_dir = Some(game_dir);
        settings.user_dir = Some(user_dir);
        settings.backup_dir = Some(backup_dir);
        settings.automatic_paths = true;
        Ok(settings)
    }

    fn require_nx2apple_idle(&mut self, game: nx2apple::Game) -> Result<()> {
        ensure!(
            self.nx2apple_operations_idle(),
            "Finish the current operation before changing NX2Apple settings or saves"
        );
        ensure!(
            !self.nx2apple_state(game).recovery_pending,
            "Resolve the interrupted NX2Apple import before changing its connection"
        );
        self.native_channel(game.id())?
            .require_installation_idle()?;
        ensure!(
            !self.native_channel(game.id())?.status.release_pending,
            "Reconnect the paired PC to acknowledge the completed {} session before syncing NX2Apple",
            game.name()
        );
        Ok(())
    }

    fn begin_nx2apple(
        &mut self,
        game: nx2apple::Game,
        transfer: Option<(nx2apple::Preview, nx2apple::Direction)>,
        trigger: nx2apple::Trigger,
    ) -> Result<()> {
        self.require_nx2apple_idle(game)?;
        ensure!(
            self.settings.nx2apple_settings(game).enabled,
            "Pair the NX2Apple folder first"
        );
        ensure!(
            trigger != nx2apple::Trigger::Automatic
                || self.settings.nx2apple_settings(game).auto_export,
            "Enable automatic PC sending for this NX2Apple connection first"
        );
        if self.settings.nx2apple_settings(game).automatic_paths {
            let settings = self.automatic_nx2apple_settings(game)?;
            if &settings != self.settings.nx2apple_settings(game) {
                self.store(|state| *state.nx2apple_settings_mut(game) = settings)?;
                *self.nx2apple_state(game) =
                    nx2apple::Status::new(self.settings.nx2apple_settings(game));
            }
        }
        if let Some((expected, _)) = &transfer {
            ensure!(
                self.nx2apple_state(game).preview.as_ref() == Some(expected),
                "The NX2Apple preview changed; check both saves again"
            );
            if trigger != nx2apple::Trigger::Review {
                ensure!(
                    transfer
                        .as_ref()
                        .is_some_and(|(_, direction)| *direction == nx2apple::Direction::ToCloud)
                        && expected.can_send_without_choice(self.settings.nx2apple_settings(game)),
                    "The cloud save no longer matches the shared copy; check both saves and choose a branch"
                );
            }
            self.audit.record(
                match trigger {
                    nx2apple::Trigger::Review => "nx2apple-save-consent",
                    nx2apple::Trigger::SyncNow => "nx2apple-save-requested",
                    nx2apple::Trigger::Automatic => "nx2apple-auto-export",
                },
                self.settings.nx2apple_settings(game).cloud_dir.as_deref(),
                None,
                None,
                match trigger {
                    nx2apple::Trigger::Review => "User confirmed NX2Apple is closed, iCloud is idle, and a complete account replacement is approved",
                    nx2apple::Trigger::SyncNow => "User requested Sync now; the cloud copy still matches the shared save and the PC game is closed",
                    nx2apple::Trigger::Automatic => "User enabled post-game PC sending; the cloud copy still matches the shared save and the PC game is closed",
                },
            )?;
        }
        let settings = self.settings.nx2apple_settings(game).clone();
        let device = self.settings.name.clone();
        let sender = self.sender.clone();
        let state = self.nx2apple_state(game);
        state.message = if transfer.is_some() && trigger == nx2apple::Trigger::Automatic {
            "Automatically backing up and sending the PC save to NX2Apple..."
        } else if transfer.is_some() {
            "Verifying snapshots, retaining a backup and syncing NX2Apple..."
        } else {
            "Checking PC and NX2Apple saves without replacing files..."
        }
        .into();
        state.preview = None;
        state.busy = true;
        // Pause only this game's channel while the folder worker owns its save paths.
        self.native_channel(game.id())?.status.updating = true;
        if let Err(error) = thread::Builder::new()
            .name("nx2apple-sync".into())
            .spawn(move || {
                let result = match transfer {
                    Some((expected, direction)) => Input::Nx2AppleSynced {
                        game,
                        trigger,
                        result: nx2apple::sync(&settings, &expected, direction, &device),
                    },
                    None => Input::Nx2ApplePreviewed {
                        game,
                        trigger,
                        result: nx2apple::preview(&settings, &device),
                    },
                };
                if sender.send(result).is_err() {
                    eprintln!(
                        "Twilight Sync stopped before the NX2Apple worker reported its result"
                    );
                }
            })
        {
            self.nx2apple_state(game).busy = false;
            self.native_channel(game.id())?.status.updating = false;
            return Err(error).context("Starting the NX2Apple worker");
        }
        Ok(())
    }

    fn native_command(&mut self, game: protocol::GameId, command: NativeCommand) -> Result<()> {
        let name = match game {
            protocol::GameId::Totk => "TotK",
            protocol::GameId::Triforce => self.source.preferences.triforce.oot_project.name(),
            protocol::GameId::Dusklight => bail!("Dusklight uses its own save commands"),
        };
        ensure!(
            (!self.self_updates.preparing && !self.source.building)
                || matches!(
                    &command,
                    NativeCommand::Refresh | NativeCommand::HistoryPage(_)
                ),
            "Wait for the current app update or source build"
        );
        let connected = self.native_supported(game);
        if game == protocol::GameId::Triforce
            && matches!(
                &command,
                NativeCommand::Launch { .. } | NativeCommand::Continue { .. }
            )
        {
            self.source
                .preferences
                .triforce
                .oot_project
                .require_enabled()?;
            ensure!(
                source_build::OotProject::from_executable(&self.triforce.executable()?)?
                    == source_build::OotProject::Longshot,
                "Triforce is no longer available for play. Switch to or locate Longshot first; existing saves are retained."
            );
        }
        let frames = match command {
            NativeCommand::Refresh => {
                self.native_channel(game)?.refresh()?;
                if connected {
                    vec![Event::TotkRequest]
                } else {
                    if self.ready() {
                        self.native_channel(game)?.status.message = format!(
                            "Update both managers for {name} sync; other supported game channels remain available."
                        );
                    }
                    Vec::new()
                }
            }
            NativeCommand::Send => {
                ensure!(
                    connected,
                    "Connect an updated paired manager before sending {name} saves"
                );
                self.native_channel(game)?.offer()?
            }
            NativeCommand::Accept(approved) => {
                ensure!(connected, "Reconnect the updated paired manager first");
                self.audit.record(
                    &format!("{}-save-consent", name.to_ascii_lowercase()),
                    None,
                    None,
                    Some(&self.peer_key()?),
                    if approved {
                        "Receiver approved a complete native save replacement with a rollback copy"
                    } else {
                        "Receiver kept local progress"
                    },
                )?;
                self.native_channel(game)?.accept(approved)?
            }
            NativeCommand::SetExecutable(path) => {
                if game == protocol::GameId::Triforce {
                    source_build::OotProject::from_executable(&path)?.require_enabled()?;
                    ensure!(
                        source_build::OotProject::from_executable(&path)?
                            == self.source.preferences.triforce.oot_project,
                        "Select the matching OOT project before locating its executable"
                    );
                    self.require_oot_switch_idle()?;
                    let directory = crate::native::Game::Triforce.installation(&path)?;
                    self.triforce.switch_oot_installation(&directory)?;
                } else {
                    self.native_channel(game)?.set_executable(&path)?;
                }
                self.native_channel(game)?.executable()?;
                if game == protocol::GameId::Triforce {
                    let mut preferences = self.source.preferences.clone();
                    preferences.remember_oot(
                        preferences.triforce.oot_project,
                        crate::native::Game::Triforce.installation(&path)?,
                    );
                    preferences.persist(&self.root)?;
                    self.source.preferences = preferences;
                }
                Vec::new()
            }
            NativeCommand::Launch { local_only } => {
                if game == protocol::GameId::Triforce {
                    ensure!(
                        source_build::OotProject::from_executable(&self.triforce.executable()?)?
                            == self.source.preferences.triforce.oot_project,
                        "Select the OOT project matching this installation before playing"
                    );
                }
                self.native_channel(game)?.launch(connected, local_only)?
            }
            NativeCommand::Continue { expected } => self
                .native_channel(game)?
                .continue_local(connected, expected.as_deref())?,
            NativeCommand::Resolve {
                local_hash,
                remote_hash,
                use_remote,
            } => {
                ensure!(
                    connected,
                    "Reconnect the updated paired manager before resolving {name} branches"
                );
                self.native_channel(game)?
                    .resolve(&local_hash, &remote_hash, use_remote)?
            }
            NativeCommand::HistoryPage(before) => {
                self.native_channel(game)?.history_page(before.as_deref())?;
                Vec::new()
            }
            NativeCommand::Restore { id, expected } => {
                self.native_channel(game)?
                    .restore(&id, expected.as_deref())?;
                Vec::new()
            }
            NativeCommand::Recover => {
                if connected {
                    self.native_channel(game)?.recover()?
                } else {
                    self.native_channel(game)?.recover_offline()?;
                    Vec::new()
                }
            }
            NativeCommand::AcceptRecovery(approved) => {
                ensure!(
                    connected,
                    "Reconnect both updated managers for {name} session recovery"
                );
                self.native_channel(game)?.approve_recovery(approved)?
            }
        };
        self.send_native_frames(game, frames)
    }

    fn command(&mut self, command: Command) -> Result<()> {
        if !matches!(command, Command::DesktopRecovered(_)) {
            self.error = None;
        }
        match command {
            Command::SetNx2AppleFolder { game, path } => {
                self.require_nx2apple_idle(game)?;
                let mut settings = self.automatic_nx2apple_settings(game)?;
                settings.set_cloud_dir(path)?;
                settings.validate_pairing()?;
                settings.enabled = true;
                settings.auto_export = true;
                self.store(|state| *state.nx2apple_settings_mut(game) = settings)?;
                self.nx2apple_auto[game.index()] = nx2apple::AutoExport::default();
                *self.nx2apple_state(game) =
                    nx2apple::Status::new(self.settings.nx2apple_settings(game));
                self.audit.record(
                    "nx2apple-folder-pairing",
                    self.settings.nx2apple_settings(game).cloud_dir.as_deref(),
                    None,
                    None,
                    "User chose the game's iCloud folder and enabled safe post-game PC sending; PC save paths and backups are managed automatically, PC pairing unchanged",
                )?;
                self.begin_nx2apple(game, None, nx2apple::Trigger::Review)?;
            }
            Command::SetNx2AppleEnabled { game, enabled } => {
                self.require_nx2apple_idle(game)?;
                let mut settings =
                    if enabled && self.settings.nx2apple_settings(game).automatic_paths {
                        self.automatic_nx2apple_settings(game)?
                    } else {
                        self.settings.nx2apple_settings(game).clone()
                    };
                if enabled {
                    settings.validate_pairing()?;
                }
                settings.enabled = enabled;
                if !enabled {
                    settings.base = None;
                }
                self.store(|state| *state.nx2apple_settings_mut(game) = settings)?;
                self.nx2apple_auto[game.index()] = nx2apple::AutoExport::default();
                *self.nx2apple_state(game) =
                    nx2apple::Status::new(self.settings.nx2apple_settings(game));
                self.audit.record(
                    "nx2apple-folder-pairing",
                    self.settings.nx2apple_settings(game).cloud_dir.as_deref(),
                    None,
                    None,
                    if enabled {
                        "User opted into NX2Apple folder pairing; PC pairing unchanged"
                    } else {
                        "NX2Apple unpaired; directories, saves and backups retained"
                    },
                )?;
            }
            Command::SetNx2AppleAutoExport { game, enabled } => {
                self.require_nx2apple_idle(game)?;
                ensure!(
                    self.settings.nx2apple_settings(game).enabled,
                    "Connect this game's iCloud folder first"
                );
                let mut settings = if enabled {
                    self.automatic_nx2apple_settings(game)?
                } else {
                    self.settings.nx2apple_settings(game).clone()
                };
                settings.validate_pairing()?;
                settings.auto_export = enabled;
                self.store(|state| *state.nx2apple_settings_mut(game) = settings)?;
                self.nx2apple_auto[game.index()] = nx2apple::AutoExport::default();
                *self.nx2apple_state(game) =
                    nx2apple::Status::new(self.settings.nx2apple_settings(game));
                self.audit.record(
                    "nx2apple-auto-export-setting",
                    self.settings.nx2apple_settings(game).cloud_dir.as_deref(),
                    None,
                    None,
                    if enabled {
                        "User enabled automatic PC sending after play; changed cloud copies and initial conflicts still require a choice"
                    } else {
                        "User disabled automatic PC sending; manual sync and backups remain available"
                    },
                )?;
            }
            Command::PreviewNx2Apple(game) => {
                self.begin_nx2apple(game, None, nx2apple::Trigger::Review)?
            }
            Command::SyncNx2AppleNow(game) => {
                self.begin_nx2apple(game, None, nx2apple::Trigger::SyncNow)?
            }
            Command::SyncNx2Apple {
                game,
                expected,
                direction,
                approved,
            } => {
                ensure!(
                    approved,
                    "Confirm NX2Apple is closed and approve the save replacement first"
                );
                self.begin_nx2apple(
                    game,
                    Some((*expected, direction)),
                    nx2apple::Trigger::Review,
                )?;
            }
            Command::CreateDesktopShortcut => {
                ensure!(
                    !self.desktop_shortcut_busy,
                    "Desktop shortcut repair is already running"
                );
                self.desktop_shortcut_busy = true;
                self.message = "Creating or repairing the Twilight Sync desktop shortcut...".into();
                let root = self.root.clone();
                let sender = self.sender.clone();
                thread::spawn(move || {
                    let result = crate::desktop::install_shortcut(&root);
                    if sender.send(Input::DesktopShortcutCreated(result)).is_err() {
                        eprintln!("Twilight Sync stopped before desktop shortcut repair completed");
                    }
                });
            }
            Command::SelectOotProject(project) => {
                project.require_enabled()?;
                ensure!(
                    self.source.preferences_valid && !self.source.busy,
                    "Finish the source operation or reset invalid preferences first"
                );
                self.require_oot_switch_idle()?;
                let mut preferences = self.source.preferences.clone();
                if let Some(current) = &self.triforce.status.install_path {
                    let project = match &self.triforce.status.executable {
                        Some(executable) if executable.is_file() => {
                            source_build::OotProject::from_executable(executable)?
                        }
                        _ => preferences.triforce.oot_project,
                    };
                    preferences.remember_oot(project, current.clone());
                }
                let directory = preferences.oot_install(project)?;
                let executable = crate::native::Game::Triforce.executable(&directory)?;
                if executable.is_file() {
                    ensure!(
                        source_build::OotProject::from_executable(&executable)? == project,
                        "The saved OOT project folder contains a different project's executable"
                    );
                }
                self.triforce.switch_oot_installation(&directory)?;
                preferences.triforce.oot_project = project;
                preferences.remember_oot(project, directory);
                preferences.persist(&self.root)?;
                self.source.preferences = preferences;
                self.source.plan = None;
                self.source.built = None;
                self.source.completion = None;
                self.source.error = None;
                self.source.message = format!(
                    "{} selected. Current OOT progress was carried over; any replaced target save was backed up.",
                    project.name()
                );
                self.versions_checked = None;
                if self.native_supported(protocol::GameId::Triforce) {
                    let state = self.triforce.state_event()?;
                    let shared = self.triforce.shared_state();
                    self.send_native_frames(protocol::GameId::Triforce, vec![shared, state])?;
                }
            }
            Command::SetSourcePreference { game, preference } => {
                ensure!(
                    self.source.preferences_valid && !self.source.busy,
                    "Finish the source operation or reset invalid preferences first"
                );
                ensure!(
                    game != protocol::GameId::Triforce
                        || preference.oot_project == self.source.preferences.triforce.oot_project,
                    "Use the OOT project selector to switch installations"
                );
                let mut preferences = self.source.preferences.clone();
                preferences.set(game, preference)?;
                preferences.persist(&self.root)?;
                self.source.preferences = preferences;
                self.source.error = None;
            }
            Command::ResetSourcePreferences => {
                ensure!(
                    !self.source.busy,
                    "Finish or cancel the source operation before resetting preferences"
                );
                let mut preferences = source_build::Preferences::default();
                preferences.triforce_install = self.source.preferences.triforce_install.clone();
                preferences.longshot_install = self.source.preferences.longshot_install.clone();
                preferences.persist(&self.root)?;
                self.source.preferences = preferences;
                self.source.preferences_valid = true;
                self.source.error = None;
            }
            Command::CheckSource(game) => {
                self.begin_source_operation(game, false)?;
                self.source.plan = None;
                self.source.prerequisites.clear();
                self.source.log = None;
                self.source.message = "Checking the stable source tag and full commit identity; no project code is being run...".into();
                let sender = self.sender.clone();
                let project = self.source.preferences.get(game).oot_project;
                thread::spawn(move || {
                    if sender
                        .send(Input::SourceChecked {
                            game,
                            result: source_build::check_project(game, project),
                        })
                        .is_err()
                    {
                        eprintln!("Twilight Sync stopped before the source check completed");
                    }
                });
            }
            Command::PrepareSourceTools { game, approved } => {
                ensure!(approved, "Approve the official build-tool downloads first");
                let log = source_build::new_log(&self.root, game)?;
                self.begin_source_operation(game, false)?;
                self.source.log = Some(log.clone());
                self.source.message = "Downloading and verifying official build-tool archives; no project build scripts are being run...".into();
                let root = self.root.clone();
                let sender = self.sender.clone();
                let cancel = self.source_cancel.clone();
                thread::spawn(move || {
                    let result =
                        source_build::prepare_tools(&root, game, &log, &cancel, &mut |update| {
                            sender
                                .send(Input::SourceProgress { game, update })
                                .context("Source progress receiver stopped")
                        });
                    if sender
                        .send(Input::SourceToolsReady { game, result })
                        .is_err()
                    {
                        eprintln!("Twilight Sync stopped before build-tool preparation completed");
                    }
                });
            }
            Command::InstallSourceSdk {
                game,
                setup,
                approved,
            } => {
                ensure!(
                    approved,
                    "Approve the SDK installation and package-manager prompts first"
                );
                ensure!(
                    game == protocol::GameId::Totk,
                    "This SDK setup is for TotK source builds"
                );
                let prerequisites = source_build::prerequisites(game)?;
                ensure!(
                    prerequisites
                        .iter()
                        .any(|item| item.setup == Some(setup) && !item.ready),
                    "This SDK is already available or is not needed; recheck prerequisites"
                );
                let log = source_build::new_log(&self.root, game)?;
                self.begin_source_operation(game, false)?;
                self.source.sdk_setup = Some(setup);
                self.source.log = Some(log.clone());
                self.source.message = "Preparing the selected SDK. Complete any Windows Package Manager/installer prompts; no game build runs.".into();
                let sender = self.sender.clone();
                thread::spawn(move || {
                    let result = setup
                        .run(&log, &mut |message| {
                            sender
                                .send(Input::SourceProgress {
                                    game,
                                    update: source_build::progress::Update::Stage(message),
                                })
                                .context("SDK setup progress receiver stopped")
                        })
                        .and_then(|outcome| Ok((outcome, source_build::prerequisites(game)?)));
                    if sender
                        .send(Input::SourceSdkReady {
                            game,
                            setup,
                            result,
                        })
                        .is_err()
                    {
                        eprintln!(
                            "Twilight Sync stopped before SDK setup finished; Windows installers may still be running"
                        );
                    }
                });
            }
            Command::BuildSource {
                game,
                commit,
                preference,
                approved,
            } => {
                ensure!(
                    approved,
                    "Review the selected source commit and accept the build warning first"
                );
                let plan = self
                    .source
                    .plan
                    .clone()
                    .filter(|plan| plan.game == game && plan.commit == commit)
                    .context("Check and review the current source commit before building")?;
                ensure!(
                    &preference == self.source.preferences.get(game),
                    "Build preferences changed; review and approve the current settings before building"
                );
                ensure!(
                    preference.method == source_build::Method::Source,
                    "Select Build from source first"
                );
                let (previous_install, previous_executable) = self.source_paths(game);
                source_build::validate_inputs(game, &preference, previous_install.as_deref())?;
                let log = source_build::new_log(&self.root, game)?;
                self.begin_source_operation(game, true)?;
                self.source.log = Some(log.clone());
                self.source.message = "Preparing an approved source build. Your paired PC can keep playing; existing saves and play reservations remain protected.".into();
                let root = self.root.clone();
                let sender = self.sender.clone();
                let cancel = self.source_cancel.clone();
                thread::spawn(move || {
                    let result = source_build::build(
                        &root,
                        source_build::Request {
                            plan,
                            preference,
                            previous_install,
                            previous_executable,
                            approved,
                            log,
                        },
                        &cancel,
                        &mut |update| {
                            sender
                                .send(Input::SourceProgress { game, update })
                                .context("Source progress receiver stopped")
                        },
                    );
                    if sender.send(Input::SourceBuilt { game, result }).is_err() {
                        eprintln!("Twilight Sync stopped before the source build completed");
                    }
                });
                if self.ready() {
                    self.send_state()?;
                    for native in [protocol::GameId::Totk, protocol::GameId::Triforce] {
                        if self.native_supported(native) {
                            let channel = self.native_channel(native)?;
                            let state = channel.state_event()?;
                            let shared = channel.shared_state();
                            self.send_native_frames(native, vec![shared, state])?;
                        }
                    }
                }
            }
            Command::ActivateSourceBuild(game) => {
                self.require_source_idle()?;
                let mut built = self
                    .source
                    .built
                    .clone()
                    .filter(|built| built.game == game)
                    .context("There is no completed source build for this game")?;
                let (previous, executable) = self.source_paths(game);
                let backup = source_build::prepare_activation(
                    &mut built,
                    previous.as_deref(),
                    executable.as_deref(),
                )?;
                self.source.built = Some(built.clone());
                self.activate_source(&built)?;
                self.source.completion = Some(source_build::Completion::Ready(game));
                self.source.error = None;
                self.source.message =
                    "The completed source build is now selected; current progress was preserved and verified."
                        .into();
                if let Some(backup) = backup {
                    self.source.message.push_str(&format!(
                        " Previous staged progress was backed up at {}.",
                        backup.display()
                    ));
                }
                if self.compacting_backup {
                    self.message = self.source.message.clone();
                    self.note_backup_cleanup();
                }
            }
            Command::CleanupSourceInstalls(game, project) => {
                ensure!(
                    !self.install_busy,
                    "An installation operation is already running"
                );
                self.require_source_idle()?;
                let (_, active) = self.source_paths(game);
                let active = active.context("Select the source-built game before cleanup")?;
                if game == protocol::GameId::Triforce {
                    ensure!(
                        source_build::OotProject::from_executable(&active)? == project,
                        "Select {} before requesting storage cleanup",
                        project.name()
                    );
                }
                self.message =
                    "Preparing cleanup for the currently selected source installation.".into();
                self.cleanup_replaced_install(game, None, Some(&active), true)?;
                ensure!(
                    self.compacting_backup,
                    "Could not locate the managed Games directory"
                );
            }
            Command::CancelSource => {
                ensure!(
                    self.source.busy
                        && self.source.log.is_some()
                        && self.source.sdk_setup.is_none(),
                    "There is no cancellable source build, cleanup, or tool download"
                );
                self.source_cancel.store(true, Ordering::Release);
                self.source.message = if self.compacting_backup {
                    "Stopping save preservation. The new game stays selected and remaining old files will be kept. If a folder is already being removed, it finishes first."
                } else {
                    "Cancellation requested. The current download, copy or verification may need to finish before cleanup; owned build processes will be stopped."
                }.into();
            }
            Command::Native { game, command } => self.native_command(game, command)?,
            Command::DesktopError(detail) => bail!("{detail}"),
            Command::DesktopRecovered(detail) => clear_desktop_error(&mut self.error, &detail),
            Command::RefreshSave => {
                self.refresh_save()?;
                self.refresh_history()?;
            }
            Command::RefreshTotk => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Refresh)?
            }
            Command::SendTotk => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Send)?
            }
            Command::AcceptTotk(approved) => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Accept(approved))?
            }
            Command::SetTotkExecutable(path) => {
                self.native_command(protocol::GameId::Totk, NativeCommand::SetExecutable(path))?
            }
            Command::LaunchTotk { local_only } => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Launch { local_only })?
            }
            Command::ContinueTotk { expected } => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Continue { expected })?
            }
            Command::ResolveTotk {
                local_hash,
                remote_hash,
                use_remote,
            } => self.native_command(
                protocol::GameId::Totk,
                NativeCommand::Resolve {
                    local_hash,
                    remote_hash,
                    use_remote,
                },
            )?,
            Command::TotkHistoryPage(before) => {
                self.native_command(protocol::GameId::Totk, NativeCommand::HistoryPage(before))?
            }
            Command::RestoreTotk { id, expected } => self.native_command(
                protocol::GameId::Totk,
                NativeCommand::Restore { id, expected },
            )?,
            Command::RecoverTotk => {
                self.native_command(protocol::GameId::Totk, NativeCommand::Recover)?
            }
            Command::AcceptTotkRecovery(approved) => self.native_command(
                protocol::GameId::Totk,
                NativeCommand::AcceptRecovery(approved),
            )?,
            Command::TrustNetwork => {
                self.require_idle()?;
                let network = self
                    .network
                    .as_ref()
                    .context("No verifiable private LAN")?
                    .clone();
                self.audit.record(
                    "router-approved",
                    None,
                    Some(&network.fingerprint),
                    None,
                    &format!(
                        "{}; {}; {}",
                        network.adapter, network.gateway, network.router_mac
                    ),
                )?;
                self.stop_network("Router trust changed");
                self.store(|s| s.network = Some(network.fingerprint))?;
                self.configure_sockets()?;
                self.message = "Router approved. Discovery is limited to this subnet.".into();
            }
            Command::OpenPairing => {
                ensure!(self.trusted_network(), "Approve the current router first");
                ensure!(
                    self.settings.peer.is_none(),
                    "Unpair the existing partner before pairing another"
                );
                self.require_idle()?;
                self.pairing_until = Some(Instant::now() + Duration::from_secs(120));
                self.pairing_attempts = 0;
                self.audit.record(
                    "pairing-opened",
                    None,
                    None,
                    None,
                    "Two-minute, five-attempt consent window",
                )?;
                self.message = "Open pairing on both devices. Choose Compare codes on ONE device, then approve matching codes on BOTH.".into();
            }
            Command::Connect(key) => {
                ensure!(self.link.is_none(), "A channel is already open");
                let device = self
                    .devices
                    .get(&key)
                    .context("Device announcement expired")?
                    .clone();
                ensure!(
                    self.pairing_open()
                        || self
                            .settings
                            .peer
                            .as_ref()
                            .is_some_and(|p| p.public_key == key),
                    "Open pairing on both devices"
                );
                if self.settings.peer.is_none() {
                    ensure!(device.pairing, "The other device has not opened pairing");
                }
                self.connect(device.address, Some(key), None)?;
            }
            Command::ApprovePairing => {
                ensure!(self.pairing_open(), "The pairing window expired");
                let link = self.link.as_mut().context("No pairing request")?;
                ensure!(
                    link.name.is_some() && !link.committed,
                    "Wait for the authenticated device details"
                );
                link.local_approved = true;
                self.send(&Event::ApprovePairing)?;
                self.complete_pairing()?;
            }
            Command::RejectPairing => {
                self.audit.record(
                    "pairing-rejected",
                    None,
                    None,
                    self.link.as_ref().map(|l| l.key.as_str()),
                    "Local user rejected the code",
                )?;
                self.pairing_until = None;
                self.disconnect("Pairing rejected by the local user");
            }
            Command::SetExecutable(path) => {
                self.require_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish pending transfers before changing the game executable"
                );
                ensure_safe_path(&path)?;
                ensure!(
                    path.is_file()
                        && path
                            .file_name()
                            .is_some_and(|name| name.eq_ignore_ascii_case("dusklight.exe")),
                    "Select dusklight.exe"
                );
                self.store(|s| s.game_exe = Some(path))?;
                self.refresh_default_save()?;
                self.selected_release = install::selected_release(
                    &self.root,
                    &install::default_directory(protocol::GameId::Dusklight)?,
                    self.settings.game_exe.as_deref(),
                )?;
            }
            Command::SetIso(path) => {
                self.require_idle()?;
                ensure!(self.no_transfer(), "Another transfer is active");
                ensure_safe_path(&path)?;
                ensure!(path.is_file(), "Select your own disc image file");
                let format = disc::Format::from_path(&path)?;
                self.store(|s| s.iso_file = Some(path))?;
                self.message = format!(
                    "{} selected. Full original-disc verification happens before any offer.",
                    format.label()
                );
            }
            Command::SetIsoEnabled(enabled) => {
                self.require_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish the current transfer before changing disc-image permissions"
                );
                self.store(|s| s.iso_enabled = enabled)?;
                self.audit.record(
                    "iso-permission-changed",
                    None,
                    None,
                    None,
                    if enabled {
                        "Explicitly enabled by user"
                    } else {
                        "Disabled"
                    },
                )?;
            }
            Command::SetStartup(enabled) => {
                config::set_startup(enabled)?;
                self.store(|s| s.startup = enabled)?;
                self.audit.record(
                    "startup-changed",
                    None,
                    None,
                    None,
                    if enabled { "Enabled" } else { "Disabled" },
                )?;
            }
            Command::SendSave => {
                ensure!(self.ready(), "Connect your paired device first");
                self.refresh_save()?;
                self.offer_save(true)?;
            }
            Command::AcceptSave(accept) => {
                if accept {
                    let pending = self
                        .pending_save
                        .take()
                        .context("No incoming save to approve")?;
                    ensure!(pending.deadline > Instant::now(), "Save approval expired");
                    self.receive_save(pending, true)?;
                } else {
                    let pending = self
                        .pending_save
                        .take()
                        .context("No incoming save to reject")?;
                    self.send(&Event::SaveDeclined { hash: pending.hash })?;
                    self.message =
                        "Incoming save declined. Your local save was not changed.".into();
                }
            }
            Command::Launch => self.request_launch()?,
            Command::ContinueLocal { expected } => {
                ensure!(
                    self.current_hash()? == expected,
                    "Your save changed; review it before playing"
                );
                if let Some(pending) = self.pending_save.take() {
                    self.send(&Event::SaveDeclined { hash: pending.hash })?;
                }
                self.request_launch_mode(true)?;
            }
            Command::ResolveConflict {
                local_hash,
                remote_hash,
                use_remote,
            } => {
                self.resolve_conflict(&local_hash, &remote_hash, use_remote)?;
            }
            Command::Recover => {
                self.game_running = self.process.game_running();
                ensure!(
                    !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
                    "Stop every Dusklight process before recovery"
                );
                ensure!(
                    self.child.is_none() && self.launch_pending.is_none(),
                    "A managed launch is still active"
                );
                ensure!(
                    self.no_transfer(),
                    "Finish or decline transfers before recovery"
                );
                let lock = self
                    .settings
                    .play_lock
                    .as_ref()
                    .or_else(|| self.remote.as_ref().and_then(|r| r.lock.as_ref()))
                    .context("No stale play lock")?;
                let token = lock.token.clone();
                if !self.ready() {
                    self.audit.record("lock-recovered-offline", None, self.local_hash.as_deref(), None,
                        "Explicit local recovery; partner activity is unknown and divergent saves will be preserved")?;
                    self.store(|settings| settings.play_lock = None)?;
                    self.managed_token = None;
                    self.release_sent = false;
                    self.message = "Local session recovered. You can play offline; any divergent progress will need reconciliation later.".into();
                    return Ok(());
                }
                self.send(&Event::Recover {
                    token: token.clone(),
                })?;
                self.requested_recovery = Some(token);
                self.message = "Recovery requested. The other device must explicitly confirm both games are stopped.".into();
            }
            Command::AcceptRecovery(accept) => {
                self.game_running = self.process.game_running();
                let token = self
                    .pending_recovery
                    .take()
                    .context("No recovery request")?;
                ensure!(
                    !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
                    "Recovery is unsafe while a game is running"
                );
                if accept {
                    ensure!(
                        self.child.is_none() && self.launch_pending.is_none(),
                        "A managed launch is still active"
                    );
                    self.audit.record(
                        "lock-recovery-approved",
                        None,
                        None,
                        Some(&self.peer_key()?),
                        &token,
                    )?;
                    self.store(|s| s.play_lock = None)?;
                    self.managed_token = None;
                    self.send(&Event::RecoveryApproved { token })?;
                    self.send_state()?;
                } else {
                    self.send(&Event::Error {
                        message: "Play-lock recovery was declined".into(),
                    })?;
                }
            }
            Command::SendIso => {
                ensure!(
                    self.ready() && self.settings.iso_enabled,
                    "Connect your partner and explicitly enable disc-image transfer"
                );
                self.require_idle()?;
                ensure!(self.no_transfer(), "Another transfer is active");
                let path = self
                    .settings
                    .iso_file
                    .clone()
                    .context("Select your own ISO or RVZ first")?;
                let id = self.link.as_ref().context("No peer")?.id;
                let sender = self.sender.clone();
                let cancel = self.cancel_transfer.clone();
                self.iso_preparing = true;
                self.transfer =
                    "Verifying the entire reconstructed disc against the official hash...".into();
                thread::spawn(move || {
                    let result =
                        disc::verify_with_cancel(&path, cancel).map(game_file::Verified::from);
                    if sender
                        .send(Input::IsoPrepared { id, path, result })
                        .is_err()
                    {
                        eprintln!("Twilight Sync stopped before disc verification completed");
                    }
                });
            }
            Command::SetGameFileSharing { kind, enabled } => {
                self.require_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish the current transfer before changing permissions"
                );
                let mut permissions = self.game_file_permissions.clone();
                permissions.set(kind, enabled);
                permissions.persist(&self.root)?;
                self.game_file_permissions = permissions;
                self.audit.record(
                    "game-file-permission-changed",
                    None,
                    None,
                    None,
                    &format!(
                        "{}: {}",
                        kind.label(),
                        if enabled {
                            "enabled by user"
                        } else {
                            "disabled"
                        }
                    ),
                )?;
            }
            Command::SendGameFile(kind) => {
                ensure!(
                    self.game_files_supported(),
                    "Connect your paired PC and update both apps for game-file transfer"
                );
                ensure!(
                    self.game_file_permissions.allows(kind),
                    "Enable this game-file transfer permission first"
                );
                self.require_file_transfer_idle(kind)?;
                ensure!(self.no_transfer(), "Another transfer is active");
                let preference = self.source.preferences.get(kind.game());
                let path = match kind {
                    GameFileKind::OotNup | GameFileKind::TotkBase => &preference.game_input,
                    GameFileKind::TotkUpdate => &preference.update,
                    GameFileKind::TotkKeys => &preference.keys,
                }
                .clone()
                .context("Select this local game input in Game setup first")?;
                let id = self.link.as_ref().context("No paired channel")?.id;
                let sender = self.sender.clone();
                let cancel = self.cancel_transfer.clone();
                self.iso_preparing = true;
                self.transfer = format!(
                    "Checking {} and calculating SHA-256 before offering it...",
                    kind.label()
                );
                thread::spawn(move || {
                    let result = game_file::verify(&path, kind, &cancel);
                    if sender
                        .send(Input::IsoPrepared { id, path, result })
                        .is_err()
                    {
                        eprintln!("Twilight Sync stopped during game-file verification");
                    }
                });
            }
            Command::AcceptIso(destination) => self.accept_iso(destination)?,
            Command::CheckRelease => self.begin_game_release_check(protocol::GameId::Dusklight)?,
            Command::CheckTotkRelease => self.begin_game_release_check(protocol::GameId::Totk)?,
            Command::CheckSelfUpdate => self.begin_self_update_check()?,
            Command::CheckSelfUpdateOnOpen => {
                if self.should_check_for_app_update(self_update::CHECK_COOLDOWN) {
                    self.begin_self_update_check()?;
                }
            }
            Command::SetAutoUpdateChecks(enabled) => {
                self_update::set_enabled(&self.root, enabled)?;
                self.audit.record(
                    "automatic-app-update-checks-changed",
                    None,
                    None,
                    None,
                    if enabled {
                        "Enabled: startup, dashboard open and every six hours; never automatic installation"
                    } else {
                        "Disabled; manual checks remain available"
                    },
                )?;
                self.self_updates.enabled = enabled;
                if enabled {
                    self.last_self_update_check = None;
                }
            }
            Command::UpdateSelf => {
                self.require_self_update_idle()?;
                ensure!(
                    !self.self_updates.checking,
                    "Wait for the current update check"
                );
                ensure!(
                    self.self_updates.available(),
                    "Check for a newer Twilight Sync release first"
                );
                let release = self
                    .self_updates
                    .latest
                    .clone()
                    .context("No verified release metadata")?;
                self.audit.record(
                    "app-update-approved",
                    None,
                    Some(&release.sha256),
                    None,
                    &release.tag,
                )?;
                self.self_updates.preparing = true;
                self.self_updates.error = None;
                self.self_updates.message = format!(
                    "Downloading and verifying Twilight Sync {}. This app remains running until the helper is ready.",
                    release.tag
                );
                let root = self.root.clone();
                let sender = self.sender.clone();
                thread::spawn(move || {
                    if sender
                        .send(Input::SelfUpdatePrepared(self_update::prepare(
                            &root, &release,
                        )))
                        .is_err()
                    {
                        eprintln!("Cannot deliver the verified self-update preparation result");
                    }
                });
            }
            Command::CancelTextures => {
                ensure!(
                    self.texture_busy && self.texture_state.cancellable,
                    "Texture activation cannot be interrupted; wait for it to finish"
                );
                self.texture_cancel.store(true, Ordering::Release);
                self.texture_state.notice = "Cancelling texture installation...".into();
                self.texture_state.cancellable = false;
            }
            Command::OpenTextureCreator(source) => {
                let entry = textures::catalog(&source)?;
                self.audit.record(
                    "texture-creator-page-opened",
                    None,
                    None,
                    None,
                    entry
                        .creator_url
                        .context("This source is local-import only")?,
                )?;
                textures::open_creator(&source)?;
            }
            Command::ImportTextures {
                source,
                version,
                path,
                preserve_unmanaged,
            } => {
                self.install_texture(source, version, path, preserve_unmanaged)?;
            }
            Command::ActivateTextures {
                id,
                preserve_unmanaged,
            } => {
                self.game_running = self.process.game_running();
                self.require_idle()?;
                self.reload_textures()?;
                let profile = self
                    .settings
                    .texture_profile
                    .clone()
                    .context("Automatic Dusklight profile detection is not ready")?;
                self.audit.record(
                    "texture-switch-requested",
                    Some(&profile),
                    id.as_deref(),
                    None,
                    "Switch is blocked while either game runs; unrelated originals are preserved",
                )?;
                self.texture_busy = true;
                self.texture_state.notice =
                    "Verifying and switching texture files; do not launch Dusklight...".into();
                let root = self.root.clone();
                let sender = self.sender.clone();
                let view = self.view.clone();
                let default_profile = self.default_profile.clone();
                let executable = self.settings.game_exe.clone();
                thread::spawn(move || {
                    let check_idle = || {
                        texture_profile_stopped(
                            &view,
                            &default_profile,
                            executable.as_deref(),
                            &profile,
                        )
                    };
                    let result = (|| {
                        textures::prepare_profile(&profile, check_idle)?;
                        textures::activate(
                            &root,
                            &profile,
                            id.as_deref(),
                            preserve_unmanaged,
                            check_idle,
                        )
                        .map(TextureOutcome::Activated)
                    })();
                    if sender.send(Input::TextureDone(result)).is_err() {
                        eprintln!("Twilight Sync stopped during texture activation");
                    }
                });
            }
            Command::RecoverTextures => {
                self.game_running = self.process.game_running();
                self.require_idle()?;
                self.texture_busy = true;
                self.texture_state.notice =
                    "Recovering the interrupted texture transaction...".into();
                let root = self.root.clone();
                let sender = self.sender.clone();
                thread::spawn(move || {
                    let result = textures::recover(&root, texture_game_stopped)
                        .map(TextureOutcome::Recovered);
                    if sender.send(Input::TextureDone(result)).is_err() {
                        eprintln!("Twilight Sync stopped during texture recovery");
                    }
                });
            }
            Command::RefreshTextures => {
                ensure!(!self.texture_busy, "Wait for the texture operation");
                self.reload_textures()?;
            }
            Command::PreviewHistory { game, id } => {
                self.history_preview = None;
                let data = match game {
                    protocol::GameId::Dusklight => {
                        self.ensure_history()?;
                        let bytes = self
                            .history
                            .as_ref()
                            .context("Save history is not available")?
                            .read(&id)?;
                        HistoryPreviewData::Dusklight(save_data::inspect(&bytes)?)
                    }
                    protocol::GameId::Totk => {
                        HistoryPreviewData::Totk(self.totk.preview_history(&id)?)
                    }
                    protocol::GameId::Triforce => {
                        HistoryPreviewData::Triforce(self.triforce.preview_history(&id)?)
                    }
                };
                self.history_preview = Some(HistoryPreview { game, id, data });
            }
            Command::ClearHistoryPreview => self.history_preview = None,
            Command::HistoryPage(before) => {
                self.history_cursor = before;
                self.refresh_history()?;
            }
            Command::RestoreSnapshot { id, expected } => {
                self.game_running = self.process.game_running();
                self.require_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish or reject pending transfers before restoring"
                );
                self.refresh_save()?;
                self.ensure_history()?;
                let bytes = self
                    .history
                    .as_ref()
                    .context("History is unavailable")?
                    .read(&id)?;
                let path = self.save_destination(&bytes)?;
                save_location::prepare(&path)?;
                self.audit.record(
                    "snapshot-restore-approved",
                    Some(&path),
                    expected.as_deref(),
                    None,
                    &id,
                )?;
                let (hash, capture) = self
                    .history
                    .as_mut()
                    .context("History is unavailable")?
                    .restore(&id, &path, expected.as_deref())?;
                self.audit.record(
                    "snapshot-restored",
                    Some(&path),
                    Some(&hash),
                    None,
                    &format!("New history commit {}", capture.id),
                )?;
                self.history_last_hash = Some(hash.clone());
                self.history_candidate = None;
                self.history_cursor = None;
                self.local_hash = Some(hash.clone());
                self.local_save = Some(save_data::inspect(&bytes)?);
                self.previous_hash = Some(hash);
                self.save_valid = true;
                self.stable = 2;
                self.stable_since = Instant::now() - Duration::from_secs(2);
                self.refresh_history()?;
                self.send_state()?;
                self.message = "Snapshot restored as a new commit. Sync still requires the normal conflict and play-lock checks.".into();
            }
            Command::Install => {
                self.require_idle()?;
                ensure!(!self.install_busy, "An installation is already running");
                self.audit.record(
                    "dusklight-install-requested",
                    None,
                    None,
                    None,
                    "Explicit Internet exception: official GitHub release only",
                )?;
                self.install_busy = true;
                self.message = "Downloading and verifying the official Windows release...".into();
                let sender = self.sender.clone();
                let previous = self.settings.game_exe.clone();
                let default_profile = self.default_profile.clone();
                thread::spawn(move || {
                    let result = (|| {
                        let directory = install::default_directory(protocol::GameId::Dusklight)?;
                        let installed = install::install_official(&directory)?;
                        if let Some(previous) = &previous {
                            ensure!(
                                !ProcessMonitor::default().game_running(),
                                "Close Dusklight before selecting the installed update"
                            );
                            let profile = save_location::profile(&default_profile, Some(previous))?;
                            let before = files::save_hash(&save_location::discover(&profile)?)?;
                            source_build::preserve_dusklight(
                                previous,
                                installed
                                    .executable
                                    .parent()
                                    .context("Installed game has no parent")?,
                            )?;
                            let next = save_location::profile(
                                &default_profile,
                                Some(&installed.executable),
                            )?;
                            ensure!(
                                !ProcessMonitor::default().game_running()
                                    && files::save_hash(&save_location::discover(&profile)?)?
                                        == before
                                    && files::save_hash(&save_location::discover(&next)?)?
                                        == before,
                                "Dusklight progress changed during installation; the previous game remains selected"
                            );
                        }
                        Ok(installed)
                    })();
                    if sender.send(Input::Installed(result)).is_err() {
                        eprintln!("Twilight Sync stopped before installation completed");
                    }
                });
            }
            Command::UpdateTotk => {
                self.game_running = self.process.game_running();
                self.require_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish pending transfers before updating TotK"
                );
                self.totk.require_update_idle()?;
                self.totk.require_app_update_idle()?;
                ensure!(
                    self.totk.status.remote_lock.is_none(),
                    "Finish or recover the partner's TotK play session before updating"
                );
                let destination = self
                    .totk
                    .status
                    .install_path
                    .clone()
                    .context("Locate the native TotK installation first")?;
                let inputs = totk_update::SetupInputs::from(
                    self.source.preferences.get(protocol::GameId::Totk),
                );
                totk_update::validate_setup_inputs(&destination, &inputs)?;
                self.audit.record(
                    "totk-update-requested",
                    Some(&destination),
                    None,
                    None,
                    "Explicit Internet and execution exception: verified official setup, automatic install/update using the user's own game files",
                )?;
                self.install_busy = true;
                self.totk.status.updating = true;
                self.message = "Downloading, verifying, and installing/updating TotK Recomp. This can take several minutes; play and save sync are paused.".into();
                self.totk.status.message = self.message.clone();
                let root = self.root.clone();
                let sender = self.sender.clone();
                thread::spawn(move || {
                    let result = totk_update::install_or_update(&root, &destination, &inputs);
                    if sender.send(Input::TotkUpdated(result)).is_err() {
                        eprintln!("Twilight Sync stopped before the TotK update completed");
                    }
                });
                if self.game_channels_ready() {
                    let state = self.totk.state_event()?;
                    self.send_totk_frames(vec![self.totk.shared_state(), state])?;
                }
            }
            Command::Unpair => {
                self.require_idle()?;
                self.totk.require_update_idle()?;
                self.triforce.require_update_idle()?;
                ensure!(
                    self.no_transfer(),
                    "Finish pending transfers before unpairing"
                );
                self.audit.record(
                    "peer-revoked",
                    None,
                    None,
                    self.settings.peer.as_ref().map(|p| p.public_key.as_str()),
                    "Local user revoked trust",
                )?;
                self.disconnect("Device unpaired");
                self.store(|s| {
                    s.peer = None;
                    s.sync_base = None;
                })?;
            }
            Command::Shutdown => {
                ensure!(
                    !self.nx2apple_busy(),
                    "Wait for NX2Apple sync to finish before quitting; the window can remain in the tray"
                );
                ensure!(
                    !self.triforce.game_running()
                        && !self.triforce.status.busy
                        && !self.triforce.status.launch_pending
                        && (!self.triforce.status.updating || self.nx2apple.recovery_pending),
                    "Stop Triforce and finish its transfers or build before quitting; the window can remain in the tray"
                );
                ensure!(
                    !self.totk.game_running()
                        && !self.totk.status.busy
                        && !self.totk.status.launch_pending
                        && (!self.totk.status.updating || self.nx2apple_totk.recovery_pending),
                    "Stop TotK and finish its transfers before quitting; the window can remain in the tray"
                );
                ensure!(
                    !self.game_running && self.child.is_none(),
                    "Stop Dusklight before quitting; close the window to the tray instead"
                );
                ensure!(
                    (!self.install_busy || self.layout_recovery || self.post_updating)
                        && !self.texture_busy
                        && !self.self_updates.preparing
                        && !self.iso_preparing,
                    "Wait for installation, textures, or disc verification to finish"
                );
                self.shutdown = true;
            }
        }
        Ok(())
    }

    fn configure_sockets(&mut self) -> Result<()> {
        if self.trusted_network() && self.listener.is_none() {
            let network = self.network.as_ref().context("Missing LAN")?;
            let listener = TcpListener::bind((network.address, protocol::PORT))
                .context("Binding the private-LAN listener")?;
            listener.set_nonblocking(true)?;
            let discovery = network
                .discovery_socket()
                .context("Binding local discovery")?;
            self.listener = Some(listener);
            self.discovery = Some(discovery);
            self.audit.record(
                "lan-enabled",
                None,
                Some(&network.fingerprint),
                None,
                &format!("Bound only to {}", network.address),
            )?;
            self.message = "Trusted LAN ready. No public listeners, cloud relay, or UPnP.".into();
        }
        Ok(())
    }

    fn stop_network(&mut self, reason: &str) {
        self.disconnect(reason);
        self.listener = None;
        self.discovery = None;
        self.devices.clear();
    }

    fn disconnect(&mut self, reason: &str) {
        self.cancel_transfer.store(true, Ordering::Release);
        if let Some(link) = self.link.take() {
            if let Err(error) =
                self.audit
                    .record("peer-disconnected", None, None, Some(&link.key), reason)
            {
                self.fatal = true;
                self.error = Some(format!("Cannot audit channel closure: {error:#}"));
            }
            let close = link
                .writer
                .lock()
                .map_err(|_| anyhow::anyhow!("Channel lock poisoned"))
                .and_then(|writer| writer.close());
            if let Err(error) = close
                && let Err(log_error) = self.audit.record(
                    "channel-close-error",
                    None,
                    None,
                    Some(&link.key),
                    &format!("{error:#}"),
                )
            {
                self.fatal = true;
                self.error = Some(format!(
                    "Audit failure while closing channel: {log_error:#}"
                ));
            }
        }
        self.remote = None;
        self.totk.reset();
        self.triforce.reset();
        self.remote_preview = None;
        self.preview_requested = None;
        self.pending_save = None;
        self.sent_save = None;
        self.pending_recovery = None;
        self.requested_recovery = None;
        self.iso_offer = None;
        self.incoming_iso = None;
        self.outgoing_iso = None;
        self.iso_verifying = None;
        self.release_sent = false;
        self.launch_pending = None;
        self.transfer.clear();
        self.message = reason.into();
    }

    fn connect(
        &mut self,
        address: SocketAddr,
        expected: Option<String>,
        accepted: Option<TcpStream>,
    ) -> Result<()> {
        ensure!(self.trusted_network(), "Network is not trusted");
        let network = self.network.as_ref().context("No LAN")?.clone();
        let std::net::IpAddr::V4(ip) = address.ip() else {
            bail!("Only local IPv4 is supported");
        };
        ensure!(
            network.allows(ip),
            "Connection target is not on the directly connected subnet"
        );
        ensure!(
            self.last_connect.elapsed() >= Duration::from_secs(2),
            "Connection attempts are rate limited"
        );
        ensure!(
            !self.connecting.swap(true, Ordering::AcqRel),
            "A handshake is already running"
        );
        if self.settings.peer.is_none() {
            if !self.pairing_open() || self.pairing_attempts >= 5 {
                self.connecting.store(false, Ordering::Release);
                bail!("Pairing is closed or its attempt budget is exhausted");
            }
            self.pairing_attempts += 1;
        }
        self.last_connect = Instant::now();
        let identity = self.identity.clone();
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = (|| -> Result<Handshake> {
                let current =
                    lan::probe().context("Fresh router verification before connection")?;
                ensure!(
                    current.fingerprint == network.fingerprint
                        && current.address == network.address,
                    "Router or source interface changed before connection"
                );
                let initiator = accepted.is_none();
                let stream = match accepted {
                    Some(stream) => stream,
                    None => {
                        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
                        socket.bind(&SocketAddr::from((network.address, 0)).into())?;
                        socket.connect_timeout(&address.into(), Duration::from_secs(5))?;
                        TcpStream::from(socket)
                    }
                };
                protocol::handshake(
                    stream,
                    identity.private_key(),
                    &network.fingerprint,
                    initiator,
                )
            })();
            let input = match result {
                Ok(session) => Input::Connected {
                    id: rand::random(),
                    session: Box::new(session),
                    expected,
                    network: network.fingerprint,
                },
                Err(error) => Input::ConnectFailed(format!("{error:#}")),
            };
            if sender.send(input).is_err() {
                eprintln!("Twilight Sync stopped during a handshake");
            }
        });
        Ok(())
    }

    fn establish(&mut self, id: u64, session: Handshake, expected: Option<String>) -> Result<()> {
        ensure!(
            session.remote_key != self.identity.public,
            "Refusing a reflected self-connection"
        );
        ensure!(
            expected
                .as_ref()
                .is_none_or(|key| *key == session.remote_key),
            "Authenticated identity differs from the selected announcement"
        );
        let committed = if let Some(peer) = &self.settings.peer {
            ensure!(
                peer.public_key == session.remote_key,
                "Peer identity has changed; trust was not replaced"
            );
            true
        } else {
            ensure!(
                self.pairing_open(),
                "Unknown identity outside a pairing window"
            );
            false
        };
        self.cancel_transfer = Arc::new(AtomicBool::new(false));
        let game_channels = self
            .devices
            .get(&session.remote_key)
            .and_then(|device| device.game_channels_seen)
            .is_some_and(|seen| seen.elapsed() < Duration::from_secs(8));
        let triforce_channels = self
            .devices
            .get(&session.remote_key)
            .and_then(|device| device.triforce_seen)
            .is_some_and(|seen| seen.elapsed() < Duration::from_secs(8));
        let game_files = self
            .devices
            .get(&session.remote_key)
            .and_then(|device| device.game_files_seen)
            .is_some_and(|seen| seen.elapsed() < Duration::from_secs(8));
        self.link = Some(Link {
            id,
            key: session.remote_key,
            name: None,
            writer: Arc::new(Mutex::new(session.writer)),
            comparison_code: session.comparison_code,
            local_approved: committed,
            remote_approved: committed,
            committed,
            ready: false,
            deadline: Instant::now() + Duration::from_secs(120),
            last_seen: Instant::now(),
            game_channels,
            triforce_channels,
            game_files,
        });
        self.remote = None;
        self.send(&Event::Hello {
            name: self.settings.name.clone(),
        })?;
        let sender = self.sender.clone();
        thread::spawn(move || {
            let mut reader = session.reader;
            loop {
                match reader.receive() {
                    Ok(event) => {
                        if sender.send(Input::Frame { id, event }).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        if sender
                            .send(Input::Disconnected {
                                id,
                                reason: format!("{error:#}"),
                            })
                            .is_err()
                        {
                            eprintln!("Twilight Sync stopped while the channel was closing");
                        }
                        break;
                    }
                }
            }
        });
        if committed {
            self.send(&Event::PairingReady)?;
        }
        self.message = if committed {
            "Authenticating your pinned partner..."
        } else {
            "Compare the code on BOTH devices before approving."
        }
        .into();
        Ok(())
    }

    fn send(&mut self, event: &Event) -> Result<()> {
        let result = {
            let link = self.link.as_ref().context("No secure channel")?;
            let scoped = if link.game_channels
                && protocol::allowed_in_game(protocol::GameId::Dusklight, event)
            {
                Some(protocol::game_packet(protocol::GameId::Dusklight, event)?)
            } else {
                None
            };
            link.writer
                .lock()
                .map_err(|_| anyhow::anyhow!("Channel writer lock poisoned"))?
                .send(scoped.as_ref().unwrap_or(event))
        };
        if let Err(error) = result {
            self.disconnect("Secure channel write failed");
            return Err(error);
        }
        Ok(())
    }

    fn complete_pairing(&mut self) -> Result<()> {
        let link = self.link.as_ref().context("No pairing channel")?;
        if link.local_approved && link.remote_approved && !link.committed {
            ensure!(link.deadline > Instant::now(), "Pairing expired");
            let peer = Peer {
                public_key: link.key.clone(),
                name: link.name.clone().context("Missing authenticated name")?,
            };
            self.audit.record(
                "pairing-approved-both",
                None,
                None,
                Some(&peer.public_key),
                "Both users confirmed the session-bound comparison code",
            )?;
            self.store(|s| s.peer = Some(peer))?;
            self.link
                .as_mut()
                .context("Missing pairing channel")?
                .committed = true;
            self.pairing_until = None;
            self.send(&Event::PairingReady)?;
        }
        Ok(())
    }

    fn event(&mut self, event: Event) -> Result<()> {
        let ready = self.ready();
        match event {
            Event::Hello { name } => {
                ensure!(config::valid_label(&name), "Invalid peer name");
                let link = self.link.as_mut().context("No channel")?;
                ensure!(link.name.is_none(), "Duplicate hello");
                link.name = Some(name);
            }
            Event::ApprovePairing => {
                ensure!(
                    self.pairing_open(),
                    "Approval outside an active pairing window"
                );
                let link = self.link.as_mut().context("No channel")?;
                ensure!(
                    link.name.is_some() && !link.remote_approved,
                    "Unexpected pairing approval"
                );
                link.remote_approved = true;
                self.complete_pairing()?;
            }
            Event::PairingReady => {
                let link = self.link.as_mut().context("No channel")?;
                ensure!(
                    link.committed && link.name.is_some() && !link.ready,
                    "Pairing is not bilaterally committed"
                );
                link.ready = true;
                self.audit.record(
                    "peer-connected",
                    None,
                    None,
                    Some(&link.key),
                    "Noise identity matches the pinned partner",
                )?;
                self.error = None;
                self.message =
                    "Secure partner connected. Saves sync when idle and conflict-free.".into();
                self.send_state()?;
            }
            Event::Ping => {}
            Event::Error { message } => {
                ensure!(
                    config::valid_label(&message)
                        || (!message.is_empty()
                            && message.len() <= 256
                            && !message.chars().any(char::is_control)),
                    "Invalid remote error"
                );
                ensure!(ready, "Unpaired peer sent an error");
                if self.iso_verifying.is_some()
                    || self
                        .iso_offer
                        .as_ref()
                        .is_some_and(|image| image.format != DiscFormat::Iso)
                    || self
                        .incoming_iso
                        .as_ref()
                        .is_some_and(|image| image.format != DiscFormat::Iso)
                {
                    self.iso_offer = None;
                    self.incoming_iso = None;
                    self.iso_verifying = None;
                    self.cancel_transfer.store(true, Ordering::Release);
                    self.cancel_transfer = Arc::new(AtomicBool::new(false));
                }
                self.sent_save = None;
                self.outgoing_iso = None;
                self.requested_recovery = None;
                self.transfer.clear();
                self.error = Some(format!("Partner: {message}"));
                self.audit.record(
                    "peer-reported-error",
                    None,
                    None,
                    Some(&self.peer_key()?),
                    &message,
                )?;
            }
            event => {
                ensure!(
                    ready,
                    "Unpaired devices cannot exchange saves, disc images, or play locks"
                );
                self.authenticated_event(event)?;
            }
        }
        Ok(())
    }

    fn authenticated_event(&mut self, event: Event) -> Result<()> {
        let peer = self.peer_key()?;
        ensure!(
            !self.maintenance
                || matches!(
                    &event,
                    Event::State { .. } | Event::Recover { .. } | Event::RecoveryApproved { .. }
                ),
            "Maintenance connections do not exchange game data or play grants"
        );
        match event {
            Event::GamePacket { game, bytes } => {
                ensure!(
                    self.link.as_ref().is_some_and(|link| link.game_channels),
                    "Game channels were not negotiated with this peer"
                );
                let event = protocol::game_event(&bytes)?;
                ensure!(
                    protocol::allowed_in_game(game, &event),
                    "Save event belongs to another game channel"
                );
                match game {
                    protocol::GameId::Dusklight => self.authenticated_event(event)?,
                    protocol::GameId::Totk | protocol::GameId::Triforce => {
                        ensure!(
                            game != protocol::GameId::Triforce || self.native_supported(game),
                            "Triforce support was not negotiated with this peer"
                        );
                        let identity = self.identity.public.clone();
                        let username = self.audit.username().to_owned();
                        let channel = self.native_channel(game)?;
                        channel.identify(&identity, &username);
                        channel.bind_peer(&peer)?;
                        let frames = channel
                            .handle(event)
                            .with_context(|| format!("{game:?} save channel"))?;
                        self.send_native_frames(game, frames)?;
                    }
                }
            }
            event @ (Event::TotkRequest
            | Event::TotkState { .. }
            | Event::TotkOffer { .. }
            | Event::TotkAccept { .. }
            | Event::TotkChunk { .. }
            | Event::TotkDone { .. }
            | Event::TotkSaved { .. }
            | Event::TotkDeclined { .. }) => {
                if let Event::TotkDone { hash } = &event {
                    self.audit.record(
                        "totk-save-commit-request",
                        None,
                        Some(hash),
                        Some(&peer),
                        "Verifying the approved complete save before transactional replacement",
                    )?;
                }
                self.totk
                    .identify(&self.identity.public, self.audit.username());
                self.totk.bind_peer(&peer)?;
                let frames = self.totk.handle(event)?;
                self.send_totk_frames(frames)?;
            }
            Event::State {
                hash,
                save_ready,
                game,
                lock,
            } => {
                ensure!(
                    hash.as_ref().is_none_or(|h| valid_hash(h)),
                    "Invalid peer save hash"
                );
                ensure!(save_ready || hash.is_none(), "Invalid peer save readiness");
                if let Some(lock) = &lock {
                    ensure!(
                        valid_hash(&lock.token)
                            && (lock.owner == peer || lock.owner == self.identity.public),
                        "Invalid remote play lock"
                    );
                }
                if !game
                    && lock.is_none()
                    && !self.game_running
                    && self.child.is_none()
                    && self
                        .settings
                        .play_lock
                        .as_ref()
                        .is_some_and(|held| held.owner == peer)
                {
                    self.audit.record(
                        "peer-session-completed-offline",
                        None,
                        hash.as_deref(),
                        Some(&peer),
                        "Owner reports no active session; saves still require normal reconciliation",
                    )?;
                    self.store(|settings| settings.play_lock = None)?;
                    self.send_state()?;
                }
                if self
                    .remote_preview
                    .as_ref()
                    .is_some_and(|preview| Some(&preview.hash) != hash.as_ref())
                {
                    self.remote_preview = None;
                }
                self.remote = Some(RemoteState {
                    hash,
                    save_ready,
                    game,
                    lock,
                });
            }
            Event::Save {
                hash,
                base,
                expected,
                manual: _,
                lease,
                bytes,
            } => {
                ensure!(
                    valid_hash(&hash)
                        && base.as_ref().is_none_or(|h| valid_hash(h))
                        && expected.as_ref().is_none_or(|h| valid_hash(h)),
                    "Invalid transfer hashes"
                );
                ensure!(
                    files::sha256(&bytes) == hash,
                    "Save payload SHA-256 mismatch"
                );
                let identity = files::validate_save(&bytes)?;
                save_location::path_for_identity(
                    self.save_profile
                        .as_deref()
                        .context("Automatic save profile is unavailable")?,
                    &identity,
                )?;
                self.ensure_save_receive_allowed(lease.as_deref())?;
                self.ensure_save_profile_current()?;
                ensure!(
                    self.pending_save.is_none()
                        && self.incoming_iso.is_none()
                        && self.iso_offer.is_none(),
                    "Another incoming transfer is pending"
                );
                let current = self.current_hash()?;
                ensure!(
                    current == expected,
                    "Local save changed since the offer was prepared"
                );
                let automatic = sync_policy::fast_forward(
                    current.as_deref(),
                    &hash,
                    self.settings.sync_base.as_deref(),
                    base.as_deref(),
                );
                let pending = PendingSave {
                    hash,
                    expected,
                    bytes,
                    lease,
                    deadline: Instant::now() + Duration::from_secs(120),
                };
                if automatic {
                    self.receive_save(pending, false)?;
                } else {
                    self.preserve_preview(pending.hash.clone(), base, pending.bytes.clone())?;
                    self.pending_save = Some(pending);
                    self.message = "Save fork detected. Both versions are preserved; compare progress before choosing a branch.".into();
                }
            }
            Event::Saved { hash } => {
                ensure!(valid_hash(&hash), "Invalid save receipt");
                ensure!(
                    self.sent_save
                        .as_ref()
                        .is_some_and(|(sent, _)| *sent == hash),
                    "Unexpected save receipt"
                );
                self.audit.record(
                    "save-acknowledged",
                    self.settings.save_file.as_deref(),
                    Some(&hash),
                    Some(&peer),
                    "Peer validated and atomically committed the save",
                )?;
                if let Some(other_hash) = self
                    .remote_preview
                    .as_ref()
                    .map(|preview| preview.hash.clone())
                    .filter(|other| other != &hash)
                    && self.current_hash()?.as_ref() == Some(&hash)
                {
                    let path = self
                        .settings
                        .save_file
                        .clone()
                        .context("Missing save location")?;
                    let bytes = files::read_save(&path)?;
                    ensure!(
                        files::sha256(&bytes) == hash,
                        "Local save changed during reconciliation acknowledgement"
                    );
                    self.ensure_history()?;
                    let captured = self
                        .history
                        .as_mut()
                        .context("History is unavailable")?
                        .record_local_resolution(&bytes, &path, &peer, &other_hash)?;
                    self.audit.record(
                        "save-fork-reconciled",
                        Some(&path),
                        Some(&hash),
                        Some(&peer),
                        &captured.id,
                    )?;
                    self.history_cursor = None;
                    self.refresh_history()?;
                }
                self.store(|s| s.sync_base = Some(hash.clone()))?;
                if let Some(remote) = &mut self.remote {
                    remote.hash = Some(hash);
                }
                self.sent_save = None;
                self.transfer.clear();
                self.message = "Save synced, verified, and backed up.".into();
            }
            Event::SavePreviewRequest { hash } => {
                ensure!(valid_hash(&hash), "Invalid preview request hash");
                if self.game_running
                    || !self.save_valid
                    || self.stable < 2
                    || self.local_hash.as_deref() != Some(hash.as_str())
                {
                    self.send_state()?;
                    return Ok(());
                }
                self.ensure_save_profile_current()?;
                let path = self
                    .settings
                    .save_file
                    .as_deref()
                    .context("Missing save location")?;
                let bytes = files::read_save(path)?;
                if files::sha256(&bytes) != hash {
                    self.send_state()?;
                    return Ok(());
                }
                self.send(&Event::SavePreview {
                    hash,
                    base: self.settings.sync_base.clone(),
                    bytes,
                })?;
            }
            Event::SavePreview { hash, base, bytes } => {
                ensure!(
                    valid_hash(&hash) && base.as_deref().is_none_or(valid_hash),
                    "Invalid preview hashes"
                );
                ensure!(
                    files::sha256(&bytes) == hash,
                    "Save preview SHA-256 mismatch"
                );
                if self
                    .preview_requested
                    .as_ref()
                    .is_none_or(|(requested, _)| requested != &hash)
                    || self
                        .remote
                        .as_ref()
                        .is_none_or(|remote| remote.hash.as_ref() != Some(&hash))
                {
                    return Ok(());
                }
                self.preserve_preview(hash, base, bytes)?;
                self.preview_requested = None;
            }
            Event::SaveDeclined { hash } => {
                ensure!(valid_hash(&hash), "Invalid declined save hash");
                if let Some((sent, _)) = &self.sent_save {
                    ensure!(sent == &hash, "Decline does not match the offered save");
                    self.sent_save = None;
                    self.transfer.clear();
                    self.message =
                        "Partner kept their save. Both branches remain unchanged.".into();
                }
            }
            Event::LeaseRequest { token, hash } => {
                ensure!(valid_hash(&token), "Invalid play-lock token");
                self.game_running = self.process.game_running();
                self.refresh_save()?;
                let result = (|| -> Result<PlayLock> {
                    ensure!(
                        self.no_transfer()
                            && (!self.install_busy || self.source.building || self.post_updating)
                            && !self.texture_busy
                            && !self.self_updates.preparing,
                        "A transfer or installation is active"
                    );
                    ensure!(
                        self.save_valid
                            && self.local_hash == hash
                            && self.remote.as_ref().is_some_and(|r| r.save_ready)
                            && self.stable >= 2,
                        "Saves must match and be stable before play"
                    );
                    ensure!(
                        !self.remote.as_ref().is_some_and(|r| r.game),
                        "Peer already reports a running game"
                    );
                    play::acquire(
                        self.settings.play_lock.as_ref(),
                        self.game_running,
                        &peer,
                        &token,
                    )
                })();
                match result {
                    Ok(lock) => {
                        self.audit.record(
                            "play-lock-granted",
                            None,
                            hash.as_deref(),
                            Some(&peer),
                            &token,
                        )?;
                        self.store(|s| s.play_lock = Some(lock))?;
                        self.send(&Event::LeaseGranted { token })?;
                        self.send_state()?;
                    }
                    Err(error) => {
                        self.audit.record(
                            "play-lock-denied",
                            None,
                            hash.as_deref(),
                            Some(&peer),
                            &format!("{error:#}"),
                        )?;
                        self.send(&Event::LeaseDenied {
                            token,
                            reason: error.to_string().chars().take(200).collect(),
                        })?;
                    }
                }
            }
            Event::LeaseGranted { token } => {
                ensure!(
                    self.launch_pending.as_deref() == Some(&token)
                        && play::matches(
                            self.settings.play_lock.as_ref(),
                            &self.identity.public,
                            &token
                        ),
                    "Unexpected play-lock grant"
                );
                ensure!(
                    !self.process.game_running(),
                    "An external Dusklight launch was detected"
                );
                ensure!(
                    self.current_hash()? == self.local_hash
                        && self.save_valid
                        && self
                            .remote
                            .as_ref()
                            .is_some_and(|r| r.save_ready && r.hash == self.local_hash),
                    "Save changed while waiting for the play-lock grant"
                );
                self.launch_pending = None;
                self.start_game(Some(token))?;
            }
            Event::LeaseDenied { token, reason } => {
                ensure!(
                    reason.len() <= 256 && !reason.chars().any(char::is_control),
                    "Invalid lock denial"
                );
                ensure!(
                    self.launch_pending.as_deref() == Some(&token),
                    "Unexpected lock denial"
                );
                self.store(|s| s.play_lock = None)?;
                self.launch_pending = None;
                self.send_state()?;
                self.error = Some(format!("Launch denied by partner: {reason}"));
            }
            Event::LeaseRelease { token, hash } => {
                ensure!(
                    valid_hash(&token) && hash.as_ref().is_none_or(|h| valid_hash(h)),
                    "Invalid release"
                );
                ensure!(
                    !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
                    "Cannot release a running game's lock"
                );
                ensure!(
                    self.save_valid && self.current_hash()? == hash,
                    "Final save must be committed before releasing play"
                );
                ensure!(
                    play::matches(self.settings.play_lock.as_ref(), &peer, &token)
                        || self.settings.play_lock.is_none(),
                    "Play lock owner or token mismatch"
                );
                self.audit.record(
                    "play-lock-released-peer",
                    None,
                    hash.as_deref(),
                    Some(&peer),
                    &token,
                )?;
                self.store(|s| s.play_lock = None)?;
                self.send(&Event::LeaseReleased { token })?;
                self.send_state()?;
            }
            Event::LeaseReleased { token } => {
                ensure!(
                    self.managed_token.as_deref() == Some(&token)
                        && self.release_sent
                        && self.child.is_none()
                        && !self.game_running,
                    "Unexpected release acknowledgement"
                );
                ensure!(
                    play::matches(
                        self.settings.play_lock.as_ref(),
                        &self.identity.public,
                        &token
                    ),
                    "Local lock changed"
                );
                self.store(|s| s.play_lock = None)?;
                self.managed_token = None;
                self.release_sent = false;
                self.audit.record(
                    "play-lock-released-local",
                    None,
                    self.local_hash.as_deref(),
                    Some(&peer),
                    &token,
                )?;
                self.send_state()?;
                self.message =
                    "Game stopped, final save synced, exclusive-play lock released.".into();
            }
            Event::Recover { token } => {
                ensure!(valid_hash(&token), "Invalid recovery token");
                ensure!(
                    !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
                    "Cannot recover while a game is running"
                );
                ensure!(
                    self.settings
                        .play_lock
                        .as_ref()
                        .is_some_and(|l| l.token == token)
                        || self
                            .remote
                            .as_ref()
                            .and_then(|r| r.lock.as_ref())
                            .is_some_and(|l| l.token == token),
                    "Recovery token does not match a durable lock"
                );
                self.pending_recovery = Some(token);
                self.message =
                    "Partner requests crash recovery. Confirm every Dusklight process is stopped."
                        .into();
            }
            Event::RecoveryApproved { token } => {
                ensure!(
                    self.requested_recovery.as_deref() == Some(&token),
                    "Unexpected recovery approval"
                );
                ensure!(
                    !self.process.game_running() && !self.remote.as_ref().is_some_and(|r| r.game),
                    "A game started during recovery"
                );
                self.audit
                    .record("lock-recovered-both", None, None, Some(&peer), &token)?;
                self.store(|s| s.play_lock = None)?;
                self.requested_recovery = None;
                self.managed_token = None;
                self.launch_pending = None;
                self.release_sent = false;
                self.send_state()?;
                self.message =
                    "Both users approved recovery. Reconcile any save conflict before playing."
                        .into();
            }
            Event::IsoOffer { id, hash, size } => {
                self.receive_disc_offer(DiscFormat::Iso, id, hash, size)?
            }
            Event::RvzOffer { id, hash, size } => {
                self.receive_disc_offer(DiscFormat::Rvz, id, hash, size)?
            }
            Event::GameFileOffer {
                id,
                hash,
                size,
                kind,
            } => {
                ensure!(
                    self.game_files_supported(),
                    "Peer game-file support was not negotiated"
                );
                self.receive_disc_offer(DiscFormat::Game(kind), id, hash, size)?;
            }
            Event::IsoAccept { id } => self.stream_iso(&id)?,
            Event::IsoChunk { id, bytes } => {
                let incoming = self
                    .incoming_iso
                    .as_mut()
                    .context("No approved disc-image transfer")?;
                ensure!(
                    incoming.id == id && !bytes.is_empty() && bytes.len() <= CHUNK_SIZE,
                    "Unexpected disc-image chunk"
                );
                ensure!(
                    !self.game_running,
                    "An external game started during disc-image transfer"
                );
                incoming.received += bytes.len() as u64;
                ensure!(
                    incoming.received <= incoming.size,
                    "Disc image exceeds approved size"
                );
                if incoming.header.len() < 0x440 {
                    let take = (0x440 - incoming.header.len()).min(bytes.len());
                    incoming.header.extend_from_slice(&bytes[..take]);
                }
                if incoming.format == DiscFormat::Rvz && incoming.header.len() >= 4 {
                    ensure!(
                        &incoming.header[..4] == b"RVZ\x01",
                        "Incoming image is not RVZ"
                    );
                }
                incoming.temporary.write_all(&bytes)?;
                incoming.sha.update(&bytes);
                if incoming.format == DiscFormat::Iso {
                    incoming.official.update(&bytes);
                }
                incoming.last_chunk = Instant::now();
                self.transfer = format!(
                    "Receiving {}: {:.1}%",
                    incoming.format.label(),
                    incoming.received as f64 * 100.0 / incoming.size as f64
                );
            }
            Event::IsoDone { id } => self.finish_iso(&id)?,
            Event::IsoReceived { id } => {
                let outgoing = self
                    .outgoing_iso
                    .as_ref()
                    .context("No outgoing disc image")?;
                ensure!(
                    outgoing.id == id && outgoing.started,
                    "Unexpected disc-image receipt"
                );
                self.audit.record(
                    "iso-acknowledged",
                    Some(&outgoing.path),
                    outgoing.format.audit_hash(&outgoing.hash),
                    Some(&peer),
                    if matches!(outgoing.format, DiscFormat::Game(_)) {
                        "Peer checked the container and SHA-256 before committing"
                    } else {
                        "Peer verified official disc hash and SHA-256 before committing"
                    },
                )?;
                let label = outgoing.format.label();
                self.outgoing_iso = None;
                self.transfer.clear();
                self.message = format!("{label} synced and verified on the other device.");
            }
            _ => bail!("Unexpected twilightProto event in the paired state"),
        }
        Ok(())
    }

    fn current_hash(&self) -> Result<Option<String>> {
        save_location::hash(
            self.save_profile
                .as_deref()
                .context("Dusklight's automatic save profile is unavailable")?,
            self.settings
                .save_file
                .as_ref()
                .context("Dusklight's automatic save location is unavailable")?,
        )
    }

    fn save_destination(&mut self, bytes: &[u8]) -> Result<PathBuf> {
        let profile = self
            .save_profile
            .clone()
            .context("Dusklight's automatic save profile is unavailable")?;
        let identity = files::validate_save(bytes)?;
        let current = self
            .settings
            .save_file
            .as_ref()
            .context("Dusklight's automatic save location is unavailable")?;
        let target = save_location::path_for_storage(
            &profile,
            &identity,
            save_location::storage_for_path(current),
        )?;
        if current != &target {
            ensure!(
                self.current_hash()?.is_none(),
                "The existing default save belongs to another game region; it will not be replaced"
            );
            let discovered = save_location::discover(&profile)?;
            ensure!(
                files::read_optional_save(&discovered)?.is_none()
                    && files::read_optional_save(&target)?.is_none(),
                "A default save appeared after approval; refresh and retry rather than overwriting it"
            );
            self.apply_automatic_save_location(profile, target.clone())?;
        }
        Ok(target)
    }

    fn ensure_save_receive_allowed(&self, lease: Option<&str>) -> Result<()> {
        ensure!(
            !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
            "Never replace saves while either game is running"
        );
        if let Some(lock) = &self.settings.play_lock {
            ensure!(
                lock.owner == self.peer_key()? && lease == Some(lock.token.as_str()),
                "Save transfer does not own the finalization lock"
            );
        } else {
            ensure!(lease.is_none(), "Unexpected finalization token");
        }
        Ok(())
    }

    fn ensure_save_profile_current(&self) -> Result<()> {
        if self.settings.play_lock.is_none() {
            ensure!(
                self.save_profile.as_ref()
                    == Some(&save_location::profile(
                        &self.default_profile,
                        self.settings.game_exe.as_deref(),
                    )?),
                "Dusklight's active profile changed after the save offer; retry after automatic detection completes"
            );
            ensure!(
                save_location::binding_is_current(
                    self.save_profile
                        .as_deref()
                        .context("Missing save profile")?,
                    self.settings
                        .save_file
                        .as_deref()
                        .context("Missing save location")?,
                )?,
                "Dusklight's memory-card format changed after the save offer; retry after detection completes"
            );
        }
        Ok(())
    }

    fn receive_save(&mut self, pending: PendingSave, manual: bool) -> Result<()> {
        self.commit_save(pending, manual, true)
    }

    fn commit_save(&mut self, pending: PendingSave, manual: bool, acknowledge: bool) -> Result<()> {
        self.game_running = self.process.game_running();
        self.ensure_save_receive_allowed(pending.lease.as_deref())?;
        self.ensure_save_profile_current()?;
        let path = self.save_destination(&pending.bytes)?;
        save_location::prepare(&path)?;
        self.audit.record(
            "save-receive-approved",
            Some(&path),
            Some(&pending.hash),
            Some(&self.peer_key()?),
            if manual {
                "Explicit conflict replacement approved"
            } else {
                "Conflict-free automatic sync"
            },
        )?;
        self.ensure_history()?;
        let peer = self.peer_key()?;
        let (hash, capture) = self
            .history
            .as_mut()
            .context("History is unavailable")?
            .replace_save(
                &path,
                &pending.bytes,
                pending.expected.as_deref(),
                history::Reason::Received,
                Some(&peer),
                None,
            )?;
        self.store(|s| s.sync_base = Some(hash.clone()))?;
        self.local_hash = Some(hash.clone());
        self.local_save = Some(save_data::inspect(&pending.bytes)?);
        self.previous_hash = Some(hash.clone());
        self.save_valid = true;
        self.stable = 2;
        self.stable_since = Instant::now() - Duration::from_secs(2);
        self.history_last_hash = Some(hash.clone());
        self.history_candidate = None;
        self.history_cursor = None;
        self.refresh_history()?;
        self.audit.record(
            "save-committed",
            Some(&path),
            Some(&hash),
            Some(&self.peer_key()?),
            &format!("Validated, snapshotted, atomically replaced, and re-read; commit {}; {} old commits pruned", capture.id, capture.pruned),
        )?;
        if acknowledge {
            self.send(&Event::Saved { hash })?;
        }
        self.send_state()?;
        self.message =
            "Received save committed safely; previous version retained in compact history.".into();
        Ok(())
    }

    fn offer_save(&mut self, manual: bool) -> Result<()> {
        ensure!(
            self.ready() && self.save_valid && self.local_hash.is_some() && self.stable >= 2,
            "Wait for a stable valid save and a connected partner"
        );
        ensure!(
            !self.game_running && !self.remote.as_ref().is_some_and(|r| r.game),
            "Wait until both games are stopped"
        );
        ensure!(self.no_transfer(), "Another transfer is pending");
        let remote = self
            .remote
            .as_ref()
            .context("Waiting for partner save status")?
            .clone();
        ensure!(
            remote.save_ready,
            "Wait for automatic save detection on the other device"
        );
        let lease = if let Some(lock) = &self.settings.play_lock {
            ensure!(
                lock.owner == self.identity.public
                    && self.managed_token.as_deref() == Some(&lock.token)
                    && self.child.is_none(),
                "A play lock is held"
            );
            Some(lock.token.clone())
        } else {
            ensure!(remote.lock.is_none(), "Partner holds a play lock");
            None
        };
        let path = self
            .settings
            .save_file
            .as_ref()
            .context("Dusklight's automatic save location is unavailable")?;
        let bytes = files::read_save(path)?;
        save_location::validate_at_path(
            self.save_profile
                .as_deref()
                .context("Automatic save profile is unavailable")?,
            path,
            &bytes,
        )?;
        let hash = files::sha256(&bytes);
        if remote.hash.as_ref() == Some(&hash) {
            return Ok(());
        }
        ensure!(
            manual || remote.hash.is_none() || remote.hash == self.settings.sync_base,
            "Both saves changed; choose which save to send"
        );
        self.audit.record(
            "save-offered",
            Some(path),
            Some(&hash),
            Some(&self.peer_key()?),
            if manual {
                "User initiated; receiver must approve any conflict"
            } else {
                "Automatic, common-base checked"
            },
        )?;
        self.send(&Event::Save {
            hash: hash.clone(),
            base: self.settings.sync_base.clone(),
            expected: remote.hash,
            manual,
            lease,
            bytes,
        })?;
        self.sent_save = Some((hash, Instant::now() + Duration::from_secs(120)));
        self.transfer = "Waiting for partner save approval...".into();
        self.message = "Save sent; waiting for validated commit or conflict approval.".into();
        Ok(())
    }

    fn preserve_preview(
        &mut self,
        hash: String,
        base: Option<String>,
        bytes: Vec<u8>,
    ) -> Result<()> {
        ensure!(files::sha256(&bytes) == hash, "Save preview hash differs");
        self.ensure_save_profile_current()?;
        let summary = save_data::inspect(&bytes)?;
        let profile = self
            .save_profile
            .as_deref()
            .context("Missing save profile")?;
        save_location::path_for_identity(profile, &files::validate_save(&bytes)?)?;
        let path = self
            .settings
            .save_file
            .clone()
            .context("Missing local save location")?;
        let peer = self.peer_key()?;
        self.ensure_history()?;
        let history = self.history.as_mut().context("History is unavailable")?;
        if !self.game_running
            && self.save_valid
            && let Some(current) = files::read_optional_save(&path)?
        {
            history.capture(&current, &path, history::Reason::Observed, None)?;
        }
        let base_summary = if self.settings.sync_base == base {
            base.as_deref()
                .map(|hash| history.summary_for_hash(hash))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let captured = history.capture_branch(&bytes, &path, &peer, base.as_deref())?;
        self.audit.record(
            "save-branch-preserved",
            Some(&path),
            Some(&hash),
            Some(&peer),
            &captured.id,
        )?;
        self.remote_preview = Some(PeerPreview {
            hash,
            base,
            summary,
            base_summary,
            bytes,
        });
        self.history_cursor = None;
        self.refresh_history()?;
        Ok(())
    }

    fn save_conflict(&self) -> Option<SaveConflict> {
        let local = self.local_hash.as_ref()?;
        let remote = self
            .pending_save
            .as_ref()
            .map(|pending| &pending.hash)
            .or_else(|| self.remote.as_ref().and_then(|remote| remote.hash.as_ref()))?;
        if local == remote
            || (self.pending_save.is_none()
                && (Some(local) == self.settings.sync_base.as_ref()
                    || Some(remote) == self.settings.sync_base.as_ref()))
        {
            return None;
        }
        let preview = self
            .remote_preview
            .as_ref()
            .filter(|preview| &preview.hash == remote);
        let common_base = preview.is_none_or(|preview| preview.base == self.settings.sync_base);
        Some(SaveConflict {
            local_hash: local.clone(),
            remote_hash: remote.clone(),
            base_hash: common_base
                .then(|| self.settings.sync_base.clone())
                .flatten(),
            base: preview
                .filter(|_| common_base)
                .and_then(|preview| preview.base_summary.clone()),
            remote: preview.map(|preview| preview.summary.clone()),
        })
    }

    fn resolve_conflict(
        &mut self,
        local_hash: &str,
        remote_hash: &str,
        use_remote: bool,
    ) -> Result<()> {
        self.game_running = self.process.game_running();
        self.require_idle()?;
        ensure!(
            self.ready(),
            "Reconnect to reconcile saves; your local branch is preserved"
        );
        ensure!(
            self.current_hash()?.as_deref() == Some(local_hash),
            "Your save changed; review the new comparison"
        );
        ensure!(
            self.remote
                .as_ref()
                .is_some_and(|remote| remote.hash.as_deref() == Some(remote_hash)),
            "Partner's save changed; review the new comparison"
        );
        ensure!(
            self.sent_save.is_none()
                && self.incoming_iso.is_none()
                && self.outgoing_iso.is_none()
                && self.iso_offer.is_none()
                && !self.iso_preparing
                && self.iso_verifying.is_none(),
            "Finish other transfers before reconciling saves"
        );
        if use_remote {
            if let Some(pending) = self.pending_save.take() {
                ensure!(
                    pending.hash == remote_hash && pending.deadline > Instant::now(),
                    "Incoming save changed or expired"
                );
                return self.receive_save(pending, true);
            }
            let preview = self
                .remote_preview
                .as_ref()
                .filter(|preview| preview.hash == remote_hash)
                .context("Wait for the verified partner preview")?;
            let pending = PendingSave {
                hash: preview.hash.clone(),
                expected: Some(local_hash.into()),
                bytes: preview.bytes.clone(),
                lease: None,
                deadline: Instant::now() + Duration::from_secs(120),
            };
            self.commit_save(pending, true, false)
        } else {
            ensure!(
                self.remote_preview
                    .as_ref()
                    .is_some_and(|preview| preview.hash == remote_hash),
                "Wait for both branches to be preserved before choosing"
            );
            if let Some(pending) = self.pending_save.take() {
                self.send(&Event::SaveDeclined { hash: pending.hash })?;
            }
            self.offer_save(true)
        }
    }

    fn request_launch(&mut self) -> Result<()> {
        self.request_launch_mode(false)
    }

    fn request_launch_mode(&mut self, local_only: bool) -> Result<()> {
        self.ensure_history()?;
        if !self.textures_loaded && !self.texture_busy {
            self.reload_textures()?;
        }
        ensure!(
            !self.texture_state.recovery_needed,
            "Recover the interrupted texture switch before launching"
        );
        self.require_idle()?;
        ensure!(
            self.no_transfer()
                && !self.install_busy
                && !self.texture_busy
                && !self.self_updates.preparing,
            "Finish all transfers and installation before playing"
        );
        ensure!(
            self.settings.game_exe.as_ref().is_some_and(|p| p.is_file()),
            "Select or install Dusklight first"
        );
        self.game_running = self.process.game_running();
        ensure!(
            !self.game_running,
            "Dusklight was already launched outside this manager"
        );
        self.refresh_save()?;
        ensure!(
            self.save_valid && self.stable >= 2,
            "Wait for a stable, valid local save profile before playing"
        );
        let path = self
            .settings
            .save_file
            .clone()
            .context("Missing save location")?;
        let current = files::read_optional_save(&path)?;
        ensure!(
            current.as_deref().map(files::sha256).as_ref() == self.local_hash.as_ref(),
            "Local save changed before playing; retry after it stabilizes"
        );
        if let Some(bytes) = current {
            self.history
                .as_mut()
                .context("History is unavailable")?
                .capture(&bytes, &path, history::Reason::Observed, None)?;
            self.history_last_hash = self.local_hash.clone();
            self.history_candidate = None;
            self.history_cursor = None;
            self.refresh_history()?;
        }
        if local_only || !self.ready() {
            return self.start_game(None);
        }
        let remote = self
            .remote
            .as_ref()
            .context("Wait for the peer's save status")?;
        ensure!(
            self.save_valid
                && self.stable >= 2
                && remote.save_ready
                && self.local_hash == remote.hash,
            "Sync matching, valid saves before launching"
        );
        let token = token();
        let lock = play::acquire(
            self.settings.play_lock.as_ref(),
            self.game_running,
            &self.identity.public,
            &token,
        )?;
        self.audit.record(
            "play-lock-requested",
            None,
            self.local_hash.as_deref(),
            Some(&self.peer_key()?),
            &token,
        )?;
        self.store(|s| s.play_lock = Some(lock))?;
        self.launch_pending = Some(token.clone());
        self.send(&Event::LeaseRequest {
            token,
            hash: self.local_hash.clone(),
        })?;
        self.send_state()?;
        self.message = "Waiting for the other device's durable play-lock approval...".into();
        Ok(())
    }

    fn start_game(&mut self, lease: Option<String>) -> Result<()> {
        let executable = self
            .settings
            .game_exe
            .as_ref()
            .context("Select or install Dusklight")?;
        ensure!(
            self.save_profile.as_ref()
                == Some(&save_location::profile(
                    &self.default_profile,
                    Some(executable),
                )?),
            "Dusklight's profile changed while waiting for play approval; retry after automatic detection completes"
        );
        ensure!(
            save_location::binding_is_current(
                self.save_profile
                    .as_deref()
                    .context("Missing save profile")?,
                self.settings
                    .save_file
                    .as_deref()
                    .context("Missing save location")?,
            )?,
            "Dusklight's memory-card format changed while waiting for play approval"
        );
        let child = play::launch(executable)?;
        let protected = lease.is_some();
        self.managed_token = lease;
        self.child = Some(child);
        self.game_running = true;
        self.audit.record(
            "game-started",
            Some(executable),
            self.local_hash.as_deref(),
            self.settings
                .peer
                .as_ref()
                .map(|peer| peer.public_key.as_str()),
            if protected {
                "Both devices durably reserved the same exclusive-play lock"
            } else {
                "Independent local play; progress retained for later reconciliation"
            },
        )?;
        self.send_state()?;
        self.message = if protected {
            "Dusklight is running with online play protection."
        } else if self.ready() {
            "Playing this PC's save branch. Other progress remains preserved for reconciliation."
        } else {
            "Playing offline. Progress stays on this PC until your partner reconnects."
        }
        .into();
        Ok(())
    }

    fn send_totk_frames(&mut self, frames: Vec<Event>) -> Result<()> {
        self.send_native_frames(protocol::GameId::Totk, frames)
    }

    fn send_native_frames(&mut self, game: protocol::GameId, frames: Vec<Event>) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        ensure!(
            game != protocol::GameId::Triforce || self.native_supported(game),
            "Update both managers before exchanging Triforce saves or play reservations"
        );
        let scoped = self.link.as_ref().is_some_and(|link| link.game_channels);
        let frames: Vec<_> = frames
            .into_iter()
            .map(|event| {
                if scoped {
                    protocol::game_packet(game, &event)
                } else {
                    Ok(event)
                }
            })
            .collect::<Result<_>>()?;
        if frames.len() <= 1 {
            for frame in frames {
                self.send(&frame)?;
            }
            return Ok(());
        }
        let link = self
            .link
            .as_ref()
            .context("No paired native-game transfer channel")?;
        let writer = link.writer.clone();
        let id = link.id;
        let sender = self.sender.clone();
        thread::Builder::new()
            .name(format!("{game:?}-save-send"))
            .spawn(move || {
                let result = (|| -> Result<()> {
                    for frame in frames {
                        writer
                            .lock()
                            .map_err(|_| anyhow::anyhow!("Native-game channel lock poisoned"))?
                            .send(&frame)?;
                    }
                    Ok(())
                })();
                if let Err(error) = result
                    && sender
                        .send(Input::Disconnected {
                            id,
                            reason: format!("{game:?} transfer failed: {error:#}"),
                        })
                        .is_err()
                {
                    eprintln!(
                        "Twilight Sync stopped before the TotK sender could report its failure"
                    );
                }
            })?;
        Ok(())
    }

    fn send_state(&mut self) -> Result<()> {
        if self.ready() {
            self.send(&Event::State {
                hash: if self.save_valid && !self.maintenance {
                    self.local_hash.clone()
                } else {
                    None
                },
                save_ready: self.save_valid && !self.maintenance,
                game: self.game_running,
                lock: self.settings.play_lock.clone(),
            })?;
        }
        Ok(())
    }

    fn refresh_default_save(&mut self) -> Result<()> {
        let result = self
            .resolve_default_save()
            .context("Automatic Dusklight save detection failed; no save was moved or overwritten");
        if let Err(error) = &result {
            self.save_location_error = Some(format!("{error:#}"));
            self.save_profile = None;
            if self.settings.save_file.is_some() {
                self.store(|s| {
                    s.save_file = None;
                    s.sync_base = None;
                })?;
            }
            self.local_hash = None;
            self.local_save = None;
            self.previous_hash = None;
            self.save_valid = false;
            self.stable = 0;
            self.history_candidate = None;
            self.send_state()?;
        } else if let Some(detail) = self.save_location_error.take()
            && self.error.as_deref() == Some(detail.as_str())
        {
            self.error = None;
        }
        result
    }

    fn resolve_default_save(&mut self) -> Result<()> {
        let pinned = self.save_profile.is_some()
            && (self.game_running
                || self.child.is_some()
                || self.settings.play_lock.is_some()
                || self.launch_pending.is_some()
                || !self.no_transfer());
        let profile = if pinned {
            if !self.no_transfer() {
                return Ok(());
            }
            if let Some(path) = &self.settings.save_file {
                if files::is_raw(path) {
                    if self.game_running || self.current_hash()?.is_some() {
                        return Ok(());
                    }
                } else if path.try_exists()? {
                    return Ok(());
                }
            }
            self.save_profile
                .clone()
                .context("Pinned save profile is missing")?
        } else {
            save_location::profile(&self.default_profile, self.settings.game_exe.as_deref())?
        };
        let path = if pinned {
            save_location::discover_with_storage(
                &profile,
                save_location::storage_for_path(
                    self.settings
                        .save_file
                        .as_deref()
                        .context("Missing pinned save location")?,
                ),
            )?
        } else {
            save_location::discover(&profile)?
        };
        self.apply_automatic_save_location(profile, path)
    }

    fn apply_automatic_save_location(&mut self, profile: PathBuf, path: PathBuf) -> Result<()> {
        let changed = self.settings.save_file.as_ref() != Some(&path);
        if changed || self.save_profile.is_none() {
            self.audit.record(
                "automatic-save-location",
                Some(&path),
                None,
                None,
                "Automatically resolved from Dusklight's active profile",
            )?;
        }
        if changed {
            self.store(|s| {
                s.save_file = Some(path);
                s.sync_base = None;
            })?;
            self.local_hash = None;
            self.local_save = None;
            self.previous_hash = None;
            self.save_valid = false;
            self.stable = 0;
            self.stable_since = Instant::now();
            self.history_candidate = None;
            self.history_last_hash = None;
            self.history_cursor = None;
        }
        if self.save_profile.as_ref() != Some(&profile) {
            self.textures_loaded = false;
        }
        self.save_profile = Some(profile);
        if changed {
            self.send_state()?;
        }
        Ok(())
    }

    fn refresh_save(&mut self) -> Result<()> {
        self.refresh_default_save()?;
        if self.game_running {
            self.periodic_save_hash = save_location::HashCache::default();
            self.stable = 0;
            self.stable_since = Instant::now();
            return Ok(());
        }
        if self.settings.save_file.is_none() {
            self.periodic_save_hash = save_location::HashCache::default();
            self.local_hash = None;
            self.save_valid = false;
            return Ok(());
        }
        let hash = (|| {
            let profile = self
                .save_profile
                .as_deref()
                .context("Missing save profile")?;
            let path = self
                .settings
                .save_file
                .as_deref()
                .context("Missing save location")?;
            self.periodic_save_hash
                .refresh(profile, path, Instant::now())
        })();
        match hash {
            Ok(hash) => {
                let was_valid = self.save_valid;
                self.save_valid = true;
                if hash == self.previous_hash {
                    self.stable = if self.stable_since.elapsed() >= Duration::from_secs(2) {
                        2
                    } else {
                        0
                    };
                } else {
                    self.stable = 0;
                    self.stable_since = Instant::now();
                }
                self.previous_hash = hash.clone();
                let changed = !was_valid || self.local_hash != hash;
                if changed {
                    self.local_save = match &hash {
                        Some(expected) => {
                            let bytes = files::read_save(
                                self.settings
                                    .save_file
                                    .as_deref()
                                    .context("Missing save location")?,
                            )?;
                            ensure!(
                                files::sha256(&bytes) == *expected,
                                "Save changed during inspection; retrying shortly"
                            );
                            Some(save_data::inspect(&bytes)?)
                        }
                        None => None,
                    };
                }
                self.local_hash = hash;
                if changed {
                    self.send_state()?;
                }
                Ok(())
            }
            Err(error) => {
                self.save_valid = false;
                self.stable = 0;
                self.stable_since = Instant::now();
                self.local_hash = None;
                self.local_save = None;
                self.send_state()?;
                Err(error).context("Save validation failed; no data was transferred or overwritten")
            }
        }
    }

    fn initialize_self_updates(&mut self) -> Result<()> {
        match self_update::load_enabled(&self.root) {
            Ok(enabled) => self.self_updates.enabled = enabled,
            Err(error) => {
                self.self_updates.enabled = false;
                self.self_updates.error =
                    Some(format!("Update preferences need review: {error:#}"));
                return Err(error);
            }
        }
        self.clean_completed_updates()
    }

    fn clean_completed_updates(&mut self) -> Result<()> {
        match self_update::cleanup(&self.root) {
            Ok(count) => {
                if count > 0 {
                    self.audit.record("app-update-staging-cleaned", None, None, None, &format!("Removed {count} completed/cancelled updater folders; failed backups were retained"))?;
                }
            }
            Err(error) => {
                let detail = format!("Completed update cleanup needs review: {error:#}");
                self.audit
                    .record("app-update-cleanup-failed", None, None, None, &detail)?;
                self.self_updates.error = Some(detail);
            }
        }
        Ok(())
    }

    fn begin_self_update_check(&mut self) -> Result<()> {
        ensure!(
            !self.self_updates.checking && !self.self_updates.preparing,
            "A Twilight Sync update operation is already running"
        );
        ensure!(
            self.last_self_update_check
                .is_none_or(|last| last.elapsed() >= self_update::CHECK_COOLDOWN),
            "Update checks are rate limited; retry shortly"
        );
        self.audit.record(
            "app-update-check-requested",
            None,
            None,
            None,
            "Official GitHub stable-release metadata only; no automatic download or installation",
        )?;
        self.last_self_update_check = Some(Instant::now());
        self.self_updates.checking = true;
        self.self_updates.error = None;
        self.self_updates.message = "Checking official Twilight Sync releases...".into();
        let sender = self.sender.clone();
        thread::spawn(move || {
            if sender
                .send(Input::SelfUpdateChecked(self_update::check()))
                .is_err()
            {
                eprintln!("Twilight Sync stopped during its app-update check");
            }
        });
        Ok(())
    }

    fn should_check_for_app_update(&self, interval: Duration) -> bool {
        !self.maintenance
            && self.self_updates.enabled
            && !self.self_updates.checking
            && !self.self_updates.preparing
            && self
                .last_self_update_check
                .is_none_or(|last| last.elapsed() >= interval)
    }

    fn reload_textures(&mut self) -> Result<()> {
        let profile =
            save_location::profile(&self.default_profile, self.settings.game_exe.as_deref())?;
        if self.settings.texture_profile.as_ref() != Some(&profile) {
            self.store(|settings| settings.texture_profile = Some(profile))?;
        }
        self.texture_state =
            textures::inventory(&self.root, self.settings.texture_profile.as_deref())?;
        self.textures_loaded = true;
        Ok(())
    }

    fn ensure_history(&mut self) -> Result<()> {
        if self.history.is_none() {
            self.history = Some(History::open(
                &self.root,
                self.audit.username(),
                &self.identity.public,
            )?);
        }
        if !self.migrated_backups {
            let migrated = self
                .history
                .as_mut()
                .context("History is unavailable")?
                .migrate_backups(&self.root.join("backups"))?;
            if migrated > 0 {
                self.audit.record("legacy-backups-migrated", None, None, None, &format!("{migrated} verified backups migrated into compressed history before deleting originals"))?;
            }
            self.migrated_backups = true;
        }
        self.history
            .as_mut()
            .context("History is unavailable")?
            .ensure_ready()?;
        Ok(())
    }

    fn refresh_history(&mut self) -> Result<()> {
        self.ensure_history()?;
        self.history_page = self
            .history
            .as_ref()
            .context("History is unavailable")?
            .page(self.history_cursor.as_deref())?;
        Ok(())
    }

    fn snapshot_tick(&mut self) -> Result<()> {
        let Some(path) = self.settings.save_file.clone() else {
            return Ok(());
        };
        ensure_safe_path(&path)?;
        if !path.try_exists()? {
            self.history_candidate = None;
            return Ok(());
        }
        let bytes = match files::read_optional_save(&path).and_then(|bytes| {
            if let Some(bytes) = &bytes {
                save_location::validate_at_path(
                    self.save_profile
                        .as_deref()
                        .context("Automatic save profile is unavailable")?,
                    &path,
                    bytes,
                )?;
            }
            Ok(bytes)
        }) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.history_candidate = None;
                return Ok(());
            }
            Err(error) if self.game_running => {
                let notice = format!("Waiting for a complete valid in-game save: {error:#}");
                if self.history_page.notice.as_deref() != Some(&notice) {
                    self.audit.record(
                        "snapshot-waiting-for-stable-save",
                        Some(&path),
                        None,
                        None,
                        &notice,
                    )?;
                }
                self.history_page.notice = Some(notice);
                self.history_candidate = None;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let hash = files::sha256(&bytes);
        if self
            .history_candidate
            .as_ref()
            .is_none_or(|(candidate, _)| *candidate != hash)
        {
            self.history_candidate = Some((hash, Instant::now()));
            return Ok(());
        }
        if self
            .history_candidate
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() < Duration::from_secs(2))
        {
            return Ok(());
        }
        self.history_page.notice = None;
        if self.history_last_hash.as_ref() == Some(&hash) {
            return Ok(());
        }
        self.ensure_history()?;
        let captured = self
            .history
            .as_mut()
            .context("History is unavailable")?
            .capture(&bytes, &path, history::Reason::Observed, None)?;
        if captured.added {
            self.audit.record(
                "save-snapshot-created",
                Some(&path),
                Some(&hash),
                None,
                &format!(
                    "commit {}; {} old commits pruned",
                    captured.id, captured.pruned
                ),
            )?;
        }
        self.local_hash = Some(hash.clone());
        self.local_save = Some(save_data::inspect(&bytes)?);
        self.save_valid = true;
        self.history_last_hash = Some(hash);
        self.history_cursor = None;
        self.refresh_history()?;
        self.send_state()?;
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        if self.layout_recovery {
            if self.link.is_some() {
                self.stop_network("Game folder recovery is pending; play locks were preserved");
            }
            self.install_busy = false;
            let idle = self.require_source_idle();
            self.install_busy = true;
            idle?;
            let migration = game_layout::load(&self.root)?;
            self.complete_game_layout(&migration)?;
        }
        if self.should_check_for_app_update(self_update::CHECK_INTERVAL) {
            self.begin_self_update_check()?;
        }
        if !self.self_updates.preparing
            && self.last_self_update_cleanup.elapsed() >= Duration::from_secs(60)
        {
            self.last_self_update_cleanup = Instant::now();
            self.clean_completed_updates()?;
        }
        if self.network.is_some() && self.last_verified.elapsed() > Duration::from_secs(12) {
            self.stop_network("Router verification is stale; all network activity stopped");
            self.network = None;
            bail!("Router verification exceeded its freshness limit");
        }
        if self.last_network.elapsed() >= Duration::from_secs(5) && !self.network_job {
            self.last_network = Instant::now();
            self.network_job = true;
            let sender = self.sender.clone();
            thread::spawn(move || {
                if sender.send(Input::Network(lan::probe())).is_err() {
                    eprintln!("Twilight Sync stopped during the LAN check");
                }
            });
        }
        if self.trusted_network() {
            self.network_tick()?;
        }
        if self.last_ping.elapsed() >= Duration::from_secs(5) {
            self.last_ping = Instant::now();
            if self.link.is_some() {
                self.send(&Event::Ping)?;
                self.send_state()?;
            }
        }
        if self.link.as_ref().is_some_and(|l| {
            (!l.ready && l.deadline < Instant::now())
                || l.last_seen.elapsed() > Duration::from_secs(20)
        }) {
            self.disconnect("Pairing or heartbeat timed out; play locks were preserved");
        }
        if self
            .iso_verifying
            .as_ref()
            .is_some_and(|job| job.deadline < Instant::now())
        {
            self.disconnect("Disc verification timed out; staged data was discarded");
        }
        if self
            .pending_save
            .as_ref()
            .is_some_and(|p| p.deadline < Instant::now())
            || self
                .iso_offer
                .as_ref()
                .is_some_and(|p| p.deadline < Instant::now())
            || self
                .outgoing_iso
                .as_ref()
                .is_some_and(|p| (!p.started || p.sent) && p.deadline < Instant::now())
            || self
                .sent_save
                .as_ref()
                .is_some_and(|(_, deadline)| *deadline < Instant::now())
            || self
                .incoming_iso
                .as_ref()
                .is_some_and(|p| p.last_chunk.elapsed() > Duration::from_secs(30))
        {
            self.disconnect("Transfer approval or progress timed out; staged data discarded");
        }
        if self.last_process.elapsed() >= Duration::from_secs(1) {
            self.last_process = Instant::now();
            self.process_tick()?;
            if !self.textures_loaded && !self.texture_busy {
                self.reload_textures()?;
            }
            self.refresh_save()?;
            if self.maintenance {
                return Ok(());
            }
            self.snapshot_tick()?;
            self.sync_tick()?;
            for game in [protocol::GameId::Totk, protocol::GameId::Triforce] {
                let supported = self.native_supported(game);
                if supported {
                    let peer = self.peer_key()?;
                    self.native_channel(game)?.bind_peer(&peer)?;
                }
                match self.native_channel(game)?.tick(supported) {
                    Ok(frames) if !frames.is_empty() => self.send_native_frames(game, frames)?,
                    Ok(_) => {}
                    Err(error) => {
                        self.native_channel(game)?.status.message =
                            format!("{game:?} sync needs attention: {error:#}");
                    }
                }
            }
            self.nx2apple_tick(Instant::now())?;
            self.try_game_layout()?;
            self.try_post_update()?;
        }
        Ok(())
    }

    fn complete_game_layout(&mut self, migration: &game_layout::Migration) -> Result<()> {
        migration.apply(source_build::games_stopped)?;
        self.settings = Settings::load(&self.root)?;
        self.source.preferences = source_build::Preferences::load(&self.root)?;
        let old_source = self
            .source
            .built
            .as_ref()
            .and_then(|built| migration.source_backup(built));
        if let Some(built) = &mut self.source.built {
            built.directory = migration.mapped_path(&built.directory);
            built.executable = migration.mapped_path(&built.executable);
        }
        match migration.game {
            protocol::GameId::Totk => self.totk.reload_installation()?,
            protocol::GameId::Triforce => self.triforce.reload_installation()?,
            protocol::GameId::Dusklight => self.refresh_default_save()?,
        }
        self.textures_loaded = false;
        self.versions_checked = None;
        self.audit.record(
            "managed-game-relocated",
            Some(&migration.destination),
            None,
            None,
            &format!(
                "{:?}; prior folder retained at {}",
                migration.game,
                migration
                    .backup()
                    .map_or_else(|| "not needed".into(), |path| path.display().to_string())
            ),
        )?;
        migration.finish(&self.root)?;
        self.layout_recovery = false;
        self.install_busy = false;
        self.post_update_due = true;
        self.message = format!(
            "{:?} is now installed in {}. Saves, mods, inputs and settings were retained.",
            migration.game,
            migration.destination.display()
        );
        self.send_state()?;
        if let Some(backup) = old_source {
            self.start_backup_cleanup(
                migration.game,
                backup.directory.clone(),
                move |root, progress| backup.compact_with_progress(root, progress),
            )?;
        }
        Ok(())
    }

    fn note_backup_cleanup(&mut self) {
        self.message
            .push_str(" Preserving previous saves, then deleting obsolete game files without comparing game assets. Cancel safely stops save preparation; a folder already being removed finishes first.");
        self.source.message = self.message.clone();
    }

    fn start_backup_cleanup(
        &mut self,
        game: protocol::GameId,
        directory: PathBuf,
        compact: impl FnOnce(&Path, &mut game_layout::CleanupReporter<'_>) -> Result<String>
        + Send
        + 'static,
    ) -> Result<()> {
        let log = match &self.source.log {
            Some(log) if self.source.game == Some(game) => log.clone(),
            _ => source_build::new_log(&self.root, game)?,
        };
        ensure_safe_path(&log)?;
        game_layout::retain_cleanup(&self.root, &directory, true)?;
        self.compacting_backup = true;
        self.install_busy = true;
        self.source.busy = true;
        self.source.building = false;
        self.source.game = Some(game);
        self.source.error = None;
        self.source.log = Some(log.clone());
        self.source.progress.start();
        self.source
            .progress
            .apply(source_build::progress::Update::Stage(
                "Preserving previous saves; the new game is already selected.".into(),
            ));
        self.source_cancel = Arc::new(AtomicBool::new(false));
        self.note_backup_cleanup();
        let root = self.root.clone();
        let sender = self.sender.clone();
        let cancel = self.source_cancel.clone();
        thread::spawn(move || {
            let result = (|| -> Result<String> {
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .with_context(|| format!("Opening cleanup log {}", log.display()))?;
                let mut last_report: Option<Instant> = None;
                let mut last_removing = None;
                let mut checks = 0_u64;
                let mut bytes = 0_u64;
                let mut progress = |update: game_layout::CleanupProgress<'_>| {
                    if !update.removing && cancel.load(Ordering::Acquire) {
                        return Err(source_build::Cancelled.into());
                    }
                    checks += u64::from(update.bytes == 0);
                    bytes += update.bytes;
                    if last_report.is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
                        || last_removing != Some(update.removing)
                    {
                        let stage = if update.removing {
                            "Deleting obsolete game files without comparing assets. The new game is selected; this folder finishes before cancellation."
                        } else {
                            "Preserving and verifying previous saves only. Game assets are not compared; the new game is selected."
                        };
                        let activity = format!(
                            "{checks} filesystem checks; {:.2} GiB read\n{}",
                            bytes as f64 / (1024_u64.pow(3) as f64),
                            update.path.display()
                        );
                        writeln!(log, "\n{stage}\n{activity}")?;
                        sender
                            .send(Input::SourceProgress {
                                game,
                                update: source_build::progress::Update::Output(
                                    source_build::progress::Report {
                                        stage: stage.into(),
                                        unmeasurable_progress: true,
                                        activity,
                                        ..Default::default()
                                    },
                                ),
                            })
                            .context("Cleanup progress receiver stopped")?;
                        last_report = Some(Instant::now());
                        last_removing = Some(update.removing);
                    }
                    Ok(())
                };
                let result = compact(&root, &mut progress);
                match &result {
                    Ok(detail) => writeln!(log, "\n{detail}")?,
                    Err(error) if source_build::is_cancelled(error) => {
                        writeln!(log, "\n{BACKUP_CLEANUP_CANCELLED}")?
                    }
                    Err(error) => writeln!(log, "\nOld-file cleanup stopped: {error:#}")?,
                }
                let detail = result?;
                game_layout::retain_cleanup(&root, &directory, false)?;
                Ok(detail)
            })();
            if sender
                .send(Input::SourceBackupCleaned { directory, result })
                .is_err()
            {
                eprintln!("Twilight Sync stopped before it could report old-file cleanup");
            }
        });
        Ok(())
    }

    // Nothing is running, transferring, locked or being installed on either PC.
    fn games_idle(&self) -> bool {
        !(self.maintenance
            || self.install_busy
            || self.texture_busy
            || self.source.busy
            || !self.source.preferences_valid
            || self.self_updates.preparing
            || !self.no_transfer()
            || self.game_running
            || self
                .remote
                .as_ref()
                .is_some_and(|state| state.game || state.lock.is_some())
            || self.settings.play_lock.is_some()
            || self.child.is_some()
            || self.launch_pending.is_some()
            || self.pending_recovery.is_some()
            || self.requested_recovery.is_some()
            || [&self.totk.status, &self.triforce.status]
                .iter()
                .any(|state| {
                    state.running
                        || state.remote_running
                        || state.updating
                        || state.busy
                        || state.pending
                        || state.lock.is_some()
                        || state.remote_lock.is_some()
                        || state.launch_pending
                        || state.release_pending
                        || state.recovery_pending
                }))
    }

    fn try_post_update(&mut self) -> Result<()> {
        // The process check also covers games the runtime does not track, so a stopped run never restarts at once.
        if !self.post_update_due || !self.games_idle() || post_update::games_running() {
            return Ok(());
        }
        self.post_update_due = false;
        let Some(games) = self.games_root()? else {
            return Ok(());
        };
        let Some(plan) = self.post_update_plan(games)? else {
            return Ok(());
        };
        self.post_updating = true;
        self.install_busy = true;
        self.message = plan.describe();
        let root = self.root.clone();
        let log = self.root.join("build-logs").join(format!(
            "totk-shaders-{}.log",
            time::OffsetDateTime::now_utc().unix_timestamp()
        ));
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = post_update::run(&root, &plan, &log);
            if sender.send(Input::PostUpdated(result)).is_err() {
                eprintln!("Twilight Sync stopped before it could report its post-update work");
            }
        });
        Ok(())
    }

    fn post_update_plan(&self, games: PathBuf) -> Result<Option<post_update::Plan>> {
        use source_build::OotProject;
        let preferences = &self.source.preferences;
        let program =
            |path: Option<&Path>| path.filter(|path| path.is_file()).map(Path::to_path_buf);
        let project = self
            .triforce
            .status
            .executable
            .as_deref()
            .and_then(|path| OotProject::from_executable(path).ok())
            .unwrap_or(preferences.triforce.oot_project);
        let oot = |wanted: OotProject| {
            if wanted == project {
                return program(self.triforce.status.executable.as_deref());
            }
            match wanted {
                OotProject::Triforce => &preferences.triforce_install,
                OotProject::Longshot => &preferences.longshot_install,
            }
            .as_ref()
            .map(|install| install.join(wanted.executable()))
            .filter(|path| path.is_file())
        };
        let (dusklight, _) = self.source_paths(protocol::GameId::Dusklight);
        let totk = program(self.totk.status.executable.as_deref());
        let managed = vec![
            post_update::Managed {
                folder: games.join("Dusklight"),
                active: program(self.settings.game_exe.as_deref()),
            },
            post_update::Managed {
                folder: games.join("TotKRecomp"),
                active: totk.clone(),
            },
            post_update::Managed {
                folder: games.join(OotProject::Triforce.name()),
                active: oot(OotProject::Triforce),
            },
            post_update::Managed {
                folder: games.join(OotProject::Longshot.name()),
                active: oot(OotProject::Longshot),
            },
        ];
        let mut keep: Vec<PathBuf> = [
            dusklight.clone(),
            self.totk.status.install_path.clone(),
            self.triforce.status.install_path.clone(),
            preferences.triforce_install.clone(),
            preferences.longshot_install.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some(built) = &self.source.built {
            keep.push(built.directory.clone());
            keep.extend(built.source.clone());
        }
        let mut metadata = self.dusklight_metadata(dusklight.as_deref());
        if let Some(install) = &self.totk.status.install_path {
            // Both name the workspace that the in-game mod rebuild uses.
            metadata.push(install.join("twilight-source.json"));
            metadata.push(install.join("build-cache").join("rebuild.txt"));
        }
        let warm = self
            .totk
            .status
            .install_path
            .clone()
            .filter(|_| totk.is_some() && self.totk.status.verification_error.is_none());
        post_update::Plan::new(&self.root, games, managed, keep, metadata, warm.as_deref())
    }

    #[cfg(not(test))]
    fn games_root(&self) -> Result<Option<PathBuf>> {
        Ok(install::default_directory(protocol::GameId::Totk)?
            .parent()
            .map(Path::to_path_buf))
    }

    #[cfg(test)]
    fn games_root(&self) -> Result<Option<PathBuf>> {
        Ok(self.test_games.clone())
    }

    fn try_game_layout(&mut self) -> Result<()> {
        if !self.games_idle() {
            return Ok(());
        }
        for game in [
            protocol::GameId::Dusklight,
            protocol::GameId::Totk,
            protocol::GameId::Triforce,
        ] {
            let (Some(directory), Some(executable)) = self.source_paths(game) else {
                continue;
            };
            // Longshot retains its own versioned builds; never migrate it over Triforce.
            if game == protocol::GameId::Triforce
                && executable
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("longshot.exe"))
            {
                continue;
            }
            if match game {
                protocol::GameId::Dusklight => self.save_location_error.is_some(),
                protocol::GameId::Totk => self.totk.status.verification_error.is_some(),
                protocol::GameId::Triforce => self.triforce.status.verification_error.is_some(),
            } {
                continue;
            }
            if self.layout_checked.contains(&directory) {
                continue;
            }
            self.require_source_idle()?;
            let destination = install::default_directory(game)?;
            let planned = game_layout::prepare(
                &self.root,
                game,
                &directory,
                &executable,
                &destination,
                self.save_profile.as_deref(),
                &self.default_profile,
            );
            self.layout_checked.insert(directory);
            if let Some(migration) = planned? {
                self.layout_recovery = true;
                self.install_busy = true;
                let result = self.complete_game_layout(&migration);
                if result.is_err() {
                    self.install_busy = game_layout::pending(&self.root)?;
                }
                return result;
            }
        }
        Ok(())
    }

    fn network_tick(&mut self) -> Result<()> {
        let network = self.network.as_ref().context("No LAN")?.clone();
        self.devices
            .retain(|_, d| d.seen.elapsed() < Duration::from_secs(8));
        if self.last_discovery.elapsed() >= Duration::from_secs(2) {
            self.last_discovery = Instant::now();
            for magic in [
                "twilightProto/1",
                "twilightProto/2",
                "twilightProto/3",
                "twilightProto/4",
            ] {
                let bytes = serde_json::to_vec(&Advertisement {
                    magic: magic.into(),
                    network: network.fingerprint.clone(),
                    key: self.identity.public.clone(),
                    name: self.settings.name.clone(),
                    pairing: self.pairing_open(),
                })?;
                if let Some(socket) = &self.discovery {
                    socket.send_to(&bytes, (network.broadcast(), protocol::DISCOVERY_PORT))?;
                }
            }
        }
        if let Some(socket) = &self.discovery {
            let mut buffer = [0; 513];
            for _ in 0..16 {
                match socket.recv_from(&mut buffer) {
                    Ok((count, source)) => match lan::decode_advertisement(
                        &buffer[..count],
                        source,
                        &network,
                        &self.identity.public,
                    ) {
                        Ok(mut device) => {
                            if device.game_channels_seen.is_none() {
                                device.game_channels_seen = self
                                    .devices
                                    .get(&device.key)
                                    .and_then(|previous| previous.game_channels_seen)
                                    .filter(|seen| seen.elapsed() < Duration::from_secs(8));
                            }
                            if device.triforce_seen.is_none() {
                                device.triforce_seen = self
                                    .devices
                                    .get(&device.key)
                                    .and_then(|previous| previous.triforce_seen)
                                    .filter(|seen| seen.elapsed() < Duration::from_secs(8));
                            }
                            if device.game_files_seen.is_none() {
                                device.game_files_seen = self
                                    .devices
                                    .get(&device.key)
                                    .and_then(|previous| previous.game_files_seen)
                                    .filter(|seen| seen.elapsed() < Duration::from_secs(8));
                            }
                            if self.devices.contains_key(&device.key) || self.devices.len() < 32 {
                                if let Some(link) = &mut self.link
                                    && link.key == device.key
                                    && device.game_channels_seen.is_some()
                                {
                                    link.game_channels = true;
                                    link.triforce_channels |= device.triforce_seen.is_some();
                                    link.game_files |= device.game_files_seen.is_some();
                                }
                                self.devices.insert(device.key.clone(), device);
                            }
                        }
                        Err(_) => self.discovery_rejections += 1,
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error).context("Receiving local discovery"),
                }
            }
        }
        if self.discovery_rejections > 0
            && self.last_rejection_log.elapsed() >= Duration::from_secs(30)
        {
            self.audit.record(
                "discovery-rejected",
                None,
                None,
                None,
                &format!(
                    "{} invalid/untrusted announcements; contents not logged",
                    self.discovery_rejections
                ),
            )?;
            self.discovery_rejections = 0;
            self.last_rejection_log = Instant::now();
        }
        if self.link.is_none()
            && !self.connecting.load(Ordering::Acquire)
            && self.last_connect.elapsed() >= Duration::from_secs(2)
        {
            if let Some(listener) = &self.listener {
                match listener.accept() {
                    Ok((stream, source)) => {
                        let known_source = self.devices.values().any(|d| {
                            d.address.ip() == source.ip()
                                && (self
                                    .settings
                                    .peer
                                    .as_ref()
                                    .is_some_and(|p| p.public_key == d.key)
                                    || (self.pairing_open() && d.pairing))
                        });
                        if known_source {
                            self.connect(source, None, Some(stream))?;
                        } else {
                            self.discovery_rejections += 1;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error).context("Accepting local channel"),
                }
            }
            if self.link.is_none()
                && !self.connecting.load(Ordering::Acquire)
                && self.last_connect.elapsed() >= Duration::from_secs(5)
                && let Some(peer) = &self.settings.peer
                && self.identity.public > peer.public_key
                && let Some(device) = self.devices.get(&peer.public_key)
            {
                self.connect(device.address, Some(peer.public_key.clone()), None)?;
            }
        }
        Ok(())
    }

    fn process_tick(&mut self) -> Result<()> {
        let was_running = self.game_running;
        self.game_running = self.process.game_running();
        if let Some(child) = &mut self.child
            && let Some(status) = child.try_wait()?
        {
            self.audit.record(
                "game-stopped",
                self.settings.game_exe.as_deref(),
                None,
                None,
                &status.to_string(),
            )?;
            self.child = None;
            self.stable = 0;
            self.stable_since = Instant::now();
            self.release_sent = false;
            if self.managed_token.is_none() {
                self.message = "Game stopped. Local progress will sync or be compared when your partner is available.".into();
            }
        }
        if self.game_running && self.child.is_none() {
            self.message = "Dusklight was launched outside Twilight Sync. Save writes are blocked; exclusive play cannot be enforced for this launch.".into();
            if !was_running {
                self.audit.record(
                    "external-game-detected",
                    None,
                    None,
                    None,
                    "No automatic termination; sync and managed launches blocked",
                )?;
            }
        }
        if was_running != self.game_running {
            self.send_state()?;
        }
        Ok(())
    }

    fn sync_tick(&mut self) -> Result<()> {
        if (!self.ready() || self.save_conflict().is_some())
            && !self.game_running
            && self.child.is_none()
            && self.save_valid
            && self.stable >= 2
            && self.managed_token.as_deref().is_some_and(|token| {
                play::matches(
                    self.settings.play_lock.as_ref(),
                    &self.identity.public,
                    token,
                )
            })
        {
            ensure!(
                self.current_hash()? == self.local_hash,
                "Final local save changed"
            );
            self.audit.record(
                "play-session-completed-offline",
                self.settings.save_file.as_deref(),
                self.local_hash.as_deref(),
                None,
                "Final save retained locally; reconnect will reconcile before any replacement",
            )?;
            self.store(|settings| settings.play_lock = None)?;
            self.managed_token = None;
            self.release_sent = false;
            self.message = "Game stopped. Progress is saved on this PC and will sync when your partner returns.".into();
            self.send_state()?;
        }
        if !self.ready() || self.game_running || !self.save_valid || self.stable < 2 {
            return Ok(());
        }
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        if remote.game || !remote.save_ready {
            return Ok(());
        }
        if let Some(conflict) = self.save_conflict() {
            if self.no_transfer()
                && self.remote_preview.is_none()
                && self.preview_requested.as_ref().is_none_or(|(hash, sent)| {
                    hash != &conflict.remote_hash || sent.elapsed() >= Duration::from_secs(10)
                })
            {
                self.send(&Event::SavePreviewRequest {
                    hash: conflict.remote_hash.clone(),
                })?;
                self.preview_requested = Some((conflict.remote_hash, Instant::now()));
            }
            self.message = "Save fork: both PCs have different progress. Compare the branches or continue your local save.".into();
            return Ok(());
        }
        if self.local_hash == remote.hash {
            let hash = self.local_hash.clone();
            if self.settings.sync_base != hash {
                self.store(|s| s.sync_base = hash)?;
            }
            if self.managed_token.is_some()
                && self.child.is_none()
                && !self.release_sent
                && self.no_transfer()
            {
                let token = self
                    .managed_token
                    .clone()
                    .context("Missing finalization token")?;
                self.send(&Event::LeaseRelease {
                    token,
                    hash: self.local_hash.clone(),
                })?;
                self.release_sent = true;
            }
            return Ok(());
        }
        let remote = self.remote.as_ref().context("Missing peer status")?;
        if self.local_hash.is_none() {
            return Ok(());
        }
        let allowed_lock = self.settings.play_lock.as_ref().is_none_or(|l| {
            l.owner == self.identity.public
                && self.managed_token.as_deref() == Some(&l.token)
                && self.child.is_none()
        });
        if self.no_transfer()
            && allowed_lock
            && sync_policy::reconcile(
                self.local_hash.as_deref(),
                remote.hash.as_deref(),
                self.settings.sync_base.as_deref(),
            ) == sync_policy::Decision::Send
        {
            self.offer_save(false)?;
        }
        Ok(())
    }

    fn game_files_supported(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.ready && link.game_files)
    }

    fn file_transfer_enabled(&self, format: DiscFormat) -> bool {
        match format {
            DiscFormat::Game(kind) => {
                self.game_files_supported() && self.game_file_permissions.allows(kind)
            }
            _ => self.settings.iso_enabled,
        }
    }

    fn require_file_transfer_idle(&mut self, kind: GameFileKind) -> Result<()> {
        self.game_running = self.process.game_running();
        self.require_idle()?;
        ensure!(
            self.source.preferences_valid,
            "Reset invalid game-input preferences first"
        );
        let channel = self.native_channel(kind.game())?;
        channel.require_manager_restart_idle()?;
        ensure!(
            !channel.status.remote_running,
            "Close this game on the other PC before transferring its inputs"
        );
        Ok(())
    }

    fn receive_disc_offer(
        &mut self,
        format: DiscFormat,
        id: String,
        hash: String,
        size: u64,
    ) -> Result<()> {
        ensure!(
            valid_hash(&id) && valid_hash(&hash),
            "Invalid disc offer identity or hash"
        );
        format.validate_size(size)?;
        if !self.file_transfer_enabled(format) {
            let message = match format {
                DiscFormat::Game(GameFileKind::TotkKeys) => {
                    "Console-key transfer is disabled on the receiving PC. In Settings > Game-file transfers > TotK, enable console-key sharing on both PCs, then offer prod.keys again."
                }
                DiscFormat::Game(_) => {
                    "Game-file transfer is disabled on the receiving PC. Enable game-file transfers for this game on both PCs, then offer the file again."
                }
                _ => {
                    "Disc-image transfer is disabled on the receiving PC. Enable disc transfers on both PCs, then offer the image again."
                }
            };
            self.audit.record(
                "file-offer-declined",
                None,
                None,
                Some(&self.peer_key()?),
                message,
            )?;
            self.send(&Event::Error {
                message: message.into(),
            })?;
            self.error = Some(message.into());
            return Ok(());
        }
        if let DiscFormat::Game(kind) = format {
            self.require_file_transfer_idle(kind)?;
        } else {
            self.require_idle()?;
        }
        ensure!(self.no_transfer(), "A transfer is already active");
        self.iso_offer = Some(IsoOffer {
            id,
            hash,
            size,
            format,
            deadline: Instant::now() + Duration::from_secs(120),
        });
        self.message = format!(
            "Your partner offers a verified {} image. Accept only if you own this game.",
            format.label()
        );
        Ok(())
    }

    fn accept_iso(&mut self, destination: Option<PathBuf>) -> Result<()> {
        let offer = self
            .iso_offer
            .take()
            .context("No incoming disc-image offer")?;
        if let Some(destination) = destination {
            if let DiscFormat::Game(kind) = offer.format {
                self.require_file_transfer_idle(kind)?;
            } else {
                self.require_idle()?;
            }
            ensure!(
                self.file_transfer_enabled(offer.format) && offer.deadline > Instant::now(),
                "Disc-image permission or offer expired"
            );
            ensure_safe_path(&destination)?;
            ensure!(
                !destination.try_exists()?,
                "Choose a new destination; existing disc images are never overwritten"
            );
            ensure!(
                offer.format.matches_path(&destination),
                "The destination extension must match the offered {} image",
                offer.format.label()
            );
            let parent = destination
                .parent()
                .context("Destination has no directory")?;
            ensure!(parent.is_dir(), "Disc-image directory does not exist");
            ensure!(
                fs2::available_space(parent)? > offer.size + 64 * 1024 * 1024,
                "Insufficient disk space for a staged disc image"
            );
            let temporary = NamedTempFile::new_in(parent)?;
            let id = offer.id.clone();
            self.audit.record(
                "iso-receive-approved",
                Some(&destination),
                offer.format.audit_hash(&offer.hash),
                Some(&self.peer_key()?),
                "User explicitly approved this disc image and local destination",
            )?;
            self.incoming_iso = Some(IncomingIso {
                id: offer.id,
                hash: offer.hash,
                size: offer.size,
                format: offer.format,
                received: 0,
                sha: Sha256::new(),
                official: Xxh3::new(),
                header: Vec::with_capacity(0x440),
                temporary,
                destination,
                last_chunk: Instant::now(),
            });
            self.send(&Event::IsoAccept { id })?;
        } else {
            self.send(&Event::Error {
                message: "Disc-image transfer declined by the other user".into(),
            })?;
        }
        Ok(())
    }

    fn stream_iso(&mut self, id: &str) -> Result<()> {
        self.require_idle()?;
        let format = self
            .outgoing_iso
            .as_ref()
            .context("No outgoing file offer")?
            .format;
        if let DiscFormat::Game(kind) = format {
            self.require_file_transfer_idle(kind)?;
        }
        ensure!(
            self.file_transfer_enabled(format),
            "Disc-image permission was revoked"
        );
        let outgoing = self
            .outgoing_iso
            .as_mut()
            .context("No outgoing disc-image offer")?;
        ensure!(
            outgoing.id == id && !outgoing.started && outgoing.deadline > Instant::now(),
            "Unexpected disc-image acceptance"
        );
        outgoing.started = true;
        let path = outgoing.path.clone();
        let expected = outgoing.hash.clone();
        let size = outgoing.size;
        let transfer_id = outgoing.id.clone();
        let link = self.link.as_ref().context("No channel")?;
        let id = link.id;
        let writer = link.writer.clone();
        let sender = self.sender.clone();
        let cancel = self.cancel_transfer.clone();
        self.transfer = format!(
            "Streaming approved {} in bounded 32 KiB chunks...",
            format.label()
        );
        thread::spawn(move || {
            let result = (|| -> Result<()> {
                ensure_safe_path(&path)?;
                let mut file = File::open(&path)?;
                ensure!(
                    file.metadata()?.len() == size,
                    "Disc image changed since verification"
                );
                let mut buffer = zeroize::Zeroizing::new([0; CHUNK_SIZE]);
                let mut sha = Sha256::new();
                let mut total = 0_u64;
                loop {
                    ensure!(
                        !cancel.load(Ordering::Acquire),
                        "Disc-image transfer was cancelled"
                    );
                    let count = file.read(&mut buffer[..])?;
                    if count == 0 {
                        break;
                    }
                    total += count as u64;
                    ensure!(total <= size, "Disc image grew during transfer");
                    sha.update(&buffer[..count]);
                    writer
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Writer lock poisoned"))?
                        .send(&Event::IsoChunk {
                            id: transfer_id.clone(),
                            bytes: buffer[..count].to_vec(),
                        })?;
                }
                ensure!(
                    total == size && hex::encode(sha.finalize()) == expected,
                    "Disc image changed during transfer"
                );
                writer
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Writer lock poisoned"))?
                    .send(&Event::IsoDone { id: transfer_id })?;
                Ok(())
            })();
            if sender.send(Input::IsoSent { id, result }).is_err() {
                eprintln!("Twilight Sync stopped while the disc sender was finishing");
            }
        });
        Ok(())
    }

    fn finish_iso(&mut self, id: &str) -> Result<()> {
        let incoming = self.incoming_iso.take().context("No incoming disc image")?;
        ensure!(
            incoming.id == id && incoming.received == incoming.size,
            "Disc image is incomplete"
        );
        ensure!(
            !self.process.game_running(),
            "A game started while receiving the disc image"
        );
        ensure!(
            hex::encode(incoming.sha.clone().finalize()) == incoming.hash,
            "Received disc SHA-256 mismatch"
        );
        if incoming.format == DiscFormat::Iso {
            let expected = files::validate_iso_header(&incoming.header, incoming.size)?;
            ensure!(
                format!("{:032x}", incoming.official.digest128()) == expected,
                "Received ISO is not an unmodified official disc"
            );
        }
        if let DiscFormat::Game(kind) = incoming.format {
            game_file::validate_container(
                &mut File::open(incoming.temporary.path())?,
                kind,
                incoming.size,
            )?;
        }
        incoming.temporary.as_file().sync_all()?;
        let pending = PendingDisc {
            id: incoming.id,
            hash: incoming.hash,
            size: incoming.size,
            format: incoming.format,
            destination: incoming.destination,
            temporary: incoming.temporary.into_temp_path(),
        };
        if pending.format != DiscFormat::Rvz {
            return self.commit_disc(pending);
        }
        let channel = self
            .link
            .as_ref()
            .context("Missing RVZ verification channel")?
            .id;
        self.iso_verifying = Some(DiscVerification {
            channel,
            id: pending.id.clone(),
            deadline: Instant::now() + disc::VERIFY_TIMEOUT,
        });
        self.transfer = "RVZ received; verifying the reconstructed original disc...".into();
        let sender = self.sender.clone();
        let cancel = self.cancel_transfer.clone();
        std::thread::spawn(move || {
            let result = disc::verify_rvz(&pending.temporary, cancel);
            if sender
                .send(Input::IsoVerified {
                    channel,
                    pending: Box::new(pending),
                    result,
                })
                .is_err()
            {
                eprintln!("Twilight Sync stopped during RVZ verification; staging was discarded");
            }
        });
        Ok(())
    }

    fn commit_disc(&mut self, incoming: PendingDisc) -> Result<()> {
        self.game_running = self.process.game_running();
        if let DiscFormat::Game(kind) = incoming.format {
            self.require_file_transfer_idle(kind)?;
        } else {
            self.require_idle()?;
        }
        ensure!(
            self.ready() && self.trusted_network() && self.file_transfer_enabled(incoming.format),
            "Disc permission or the trusted channel changed before commit"
        );
        ensure_safe_path(&incoming.destination)?;
        incoming
            .temporary
            .persist_noclobber(&incoming.destination)
            .map_err(|e| e.error)?;
        self.audit.record(
            "iso-committed",
            Some(&incoming.destination),
            incoming.format.audit_hash(&incoming.hash),
            Some(&self.peer_key()?),
            &format!(
                "{}: transfer verified; file committed without execution",
                incoming.format.label()
            ),
        )?;
        if let DiscFormat::Game(kind) = incoming.format {
            let mut preferences = self.source.preferences.clone();
            let mut preference = preferences.get(kind.game()).clone();
            match kind {
                GameFileKind::OotNup | GameFileKind::TotkBase => {
                    preference.game_input = Some(incoming.destination)
                }
                GameFileKind::TotkUpdate => preference.update = Some(incoming.destination),
                GameFileKind::TotkKeys => preference.keys = Some(incoming.destination),
            }
            preferences.set(kind.game(), preference)?;
            preferences.persist(&self.root)?;
            self.source.preferences = preferences;
        } else {
            self.store(|s| s.iso_file = Some(incoming.destination))?;
        }
        self.send(&Event::IsoReceived { id: incoming.id })?;
        self.transfer.clear();
        self.message = format!(
            "{} received, verified, and committed.",
            incoming.format.label()
        );
        Ok(())
    }

    fn publish(&mut self) {
        self.totk.expire();
        self.triforce.expire();
        if self
            .versions_checked
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
        {
            self.versions_checked = Some(Instant::now());
            for (index, game) in [
                protocol::GameId::Dusklight,
                protocol::GameId::Totk,
                protocol::GameId::Triforce,
            ]
            .into_iter()
            .enumerate()
            {
                let (directory, _) = self.source_paths(game);
                self.installed_versions[index].refresh(game, directory.as_deref());
            }
        }
        let link = self.link.as_ref();
        let snapshot = Snapshot {
            settings: self.settings.clone(),
            public_key: self.identity.public.clone(),
            network: self.network.clone(),
            devices: self.devices.values().cloned().collect(),
            peer_name: link.and_then(|l| l.name.clone()),
            comparison_code: link
                .filter(|l| !l.committed)
                .map(|l| l.comparison_code.clone()),
            local_approved: link.is_some_and(|l| l.local_approved),
            remote_approved: link.is_some_and(|l| l.remote_approved),
            ready: self.ready(),
            connecting: self.connecting.load(Ordering::Acquire),
            pairing_open: self.pairing_open(),
            local_hash: self.local_hash.clone(),
            local_save: self.local_save.clone(),
            conflict: self.save_conflict(),
            save_profile: self.save_profile.clone(),
            save_ready: self.save_valid,
            remote_hash: self.remote.as_ref().and_then(|r| r.hash.clone()),
            game_running: self.game_running,
            remote_game: self.remote.as_ref().is_some_and(|r| r.game),
            pending_save: self.pending_save.is_some(),
            pending_iso: self.iso_offer.is_some(),
            pending_disc_format: self.iso_offer.as_ref().map(|offer| offer.format),
            game_file_permissions: self.game_file_permissions.clone(),
            game_files_supported: self.game_files_supported(),
            pending_recovery: self.pending_recovery.is_some(),
            transfer: self.transfer.clone(),
            install_busy: self.install_busy,
            layout_recovery: self.layout_recovery,
            latest_release: self.latest_release.clone(),
            latest_totk_release: self.latest_totk_release.clone(),
            selected_release: self.selected_release.clone(),
            installed_versions: self
                .installed_versions
                .each_ref()
                .map(|cache| cache.state.clone()),
            texture_busy: self.texture_busy,
            desktop_shortcut_busy: self.desktop_shortcut_busy,
            textures: self.texture_state.clone(),
            history: self.history_page.clone(),
            history_preview: self.history_preview.clone(),
            self_updates: self.self_updates.clone(),
            totk: self.totk.status.clone(),
            triforce: self.triforce.status.clone(),
            triforce_supported: self.native_supported(protocol::GameId::Triforce),
            nx2apple: self.nx2apple.clone(),
            nx2apple_totk: self.nx2apple_totk.clone(),
            source: self.source.clone(),
            message: self.message.clone(),
            error: self.error.clone(),
            shutdown: self.shutdown,
        };
        match self.view.lock() {
            Ok(mut view) => *view = snapshot,
            Err(_) => {
                self.fatal = true;
                self.shutdown = true;
                eprintln!(
                    "Twilight Sync dashboard state poisoned; shutting down without clearing play locks"
                );
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::files::ISO_SIZE;
    use std::fs;

    #[test]
    fn ui_smoke_previews_show_save_progress_and_preserved_forks() -> Result<()> {
        for scenario in ["ready", "attention"] {
            let backend = ui_smoke_backend(scenario)?;
            let snapshot = backend.snapshot()?;
            backend.command(Command::Shutdown)?;
            assert_eq!(
                snapshot
                    .local_save
                    .as_ref()
                    .context("Missing preview save")?
                    .slots[0]
                    .hearts,
                9
            );
            assert!(
                snapshot
                    .history
                    .entries
                    .iter()
                    .all(|entry| entry.summary.is_some())
            );
            assert!(
                snapshot
                    .history
                    .entries
                    .iter()
                    .any(|entry| entry.reason == history::Reason::PeerBranch)
            );
            if scenario == "attention" {
                let conflict = snapshot.conflict.context("Missing preview conflict")?;
                assert!(conflict.base.is_some() && conflict.remote.is_some());
                assert_ne!(conflict.local_hash, conflict.remote_hash);
            }
        }
        Ok(())
    }

    struct Harness {
        left: Engine,
        right: Engine,
        left_rx: Receiver<Input>,
        right_rx: Receiver<Input>,
        _directory: tempfile::TempDir,
    }

    fn nx2apple_managed_fixture(
        engine: &mut Engine,
        game: nx2apple::Game,
    ) -> Result<nx2apple::tests::Fixture> {
        let mut fixture = nx2apple::tests::Fixture::for_game(game, 7)?;
        let directory = fixture
            .settings
            .game_dir
            .as_ref()
            .context("Missing game folder")?;
        if game == nx2apple::Game::Longshot {
            fs::write(directory.join("image.bin"), b"synthetic fixture")?;
            fs::create_dir(directory.join("romfs"))?;
        }
        let profile = directory.join(game.native().profile_name());
        fs::rename(
            fixture
                .settings
                .user_dir
                .as_ref()
                .context("Missing profile")?,
            &profile,
        )?;
        fixture.settings.user_dir = Some(profile);
        fixture.cloud(9)?;
        engine
            .native_channel(game.id())?
            .set_executable(&game.native().executable(directory)?)?;
        Ok(fixture)
    }

    fn nx2apple_shared_fixture(
        harness: &mut Harness,
        game: nx2apple::Game,
    ) -> Result<nx2apple::tests::Fixture> {
        let fixture = nx2apple_managed_fixture(&mut harness.left, game)?;
        harness.left.command(Command::SetNx2AppleFolder {
            game,
            path: fixture
                .settings
                .cloud_dir
                .clone()
                .context("Missing cloud folder")?,
        })?;
        harness.pump_until(|h| !h.left.nx2apple_busy())?;
        let expected = harness
            .left
            .nx2apple_state(game)
            .preview
            .clone()
            .context("Missing first preview")?;
        harness.left.command(Command::SyncNx2Apple {
            game,
            expected: Box::new(expected),
            direction: nx2apple::Direction::ToCloud,
            approved: true,
        })?;
        harness.pump_until(|h| !h.left.nx2apple_busy())?;
        Ok(fixture)
    }

    fn change_nx2apple_pc_save(
        engine: &mut Engine,
        game: nx2apple::Game,
        marker: u8,
    ) -> Result<()> {
        let profile = engine
            .settings
            .nx2apple_settings(game)
            .user_dir
            .as_ref()
            .context("Missing profile")?;
        let identity = game.native().account(profile)?.context("Missing account")?;
        fs::write(
            profile
                .join("save")
                .join(format!("{:032x}", u128::from_le_bytes(identity)))
                .join("slot_01")
                .join("progress.sav"),
            [marker, 1, 1, 2],
        )?;
        engine.native_channel(game.id())?.refresh()
    }

    #[test]
    fn nx2apple_auto_send_waits_for_game_close_and_preserves_a_verified_cloud_backup() -> Result<()>
    {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let mut harness = Harness::new(None, None)?;
            let fixture = nx2apple_shared_fixture(&mut harness, game)?;
            let cloud = fixture
                .settings
                .cloud_dir
                .as_ref()
                .context("Missing cloud folder")?
                .join("save.dmsync");
            let before = fs::read(&cloud)?;
            change_nx2apple_pc_save(&mut harness.left, game, 8)?;
            let start = Instant::now();
            harness.left.native_channel(game.id())?.status.running = true;
            harness.left.nx2apple_tick(start)?;
            harness.left.nx2apple_tick(start + Duration::from_secs(3))?;
            assert!(!harness.left.nx2apple_busy());
            assert_eq!(fs::read(&cloud)?, before);
            harness.left.native_channel(game.id())?.status.running = false;
            harness.left.nx2apple_tick(start + Duration::from_secs(4))?;
            assert!(!harness.left.nx2apple_busy());
            harness.left.nx2apple_tick(start + Duration::from_secs(6))?;
            assert!(harness.left.nx2apple_busy());
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            let settings = harness.left.settings.nx2apple_settings(game);
            assert_eq!(
                nx2apple::preview(settings, "PC")?.decision,
                sync_policy::Decision::Matching
            );
            let mut retained_previous_cloud = false;
            let mut backups = 0;
            for entry in fs::read_dir(settings.backup_dir.as_ref().context("Missing backups")?)? {
                let path = entry?.path();
                if path.extension().is_some_and(|extension| extension == "zip") {
                    backups += 1;
                    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
                    let mut bytes = Vec::new();
                    zip.by_name("before/save.dmsync")?.read_to_end(&mut bytes)?;
                    retained_previous_cloud |= bytes == before;
                }
            }
            assert_eq!(backups, 2);
            assert!(retained_previous_cloud);
            let audit = fs::read_to_string(harness.left.root.join("logs").join("audit.jsonl"))?;
            assert_eq!(
                audit.matches("\"action\":\"nx2apple-auto-export\"").count(),
                1
            );
        }
        Ok(())
    }

    #[test]
    fn nx2apple_sync_now_sends_safe_pc_changes_even_when_background_sending_is_off() -> Result<()> {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let mut harness = Harness::new(None, None)?;
            let fixture = nx2apple_shared_fixture(&mut harness, game)?;
            harness.left.command(Command::SetNx2AppleAutoExport {
                game,
                enabled: false,
            })?;
            change_nx2apple_pc_save(&mut harness.left, game, 8)?;
            let cloud = fixture
                .settings
                .cloud_dir
                .as_ref()
                .context("Missing cloud folder")?
                .join("save.dmsync");
            let before = fs::read(&cloud)?;
            let start = Instant::now();
            harness.left.nx2apple_tick(start)?;
            harness.left.nx2apple_tick(start + Duration::from_secs(3))?;
            assert!(!harness.left.nx2apple_busy());
            assert_eq!(fs::read(&cloud)?, before);
            harness.left.command(Command::SyncNx2AppleNow(game))?;
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            let settings = harness.left.settings.nx2apple_settings(game);
            assert!(!settings.auto_export);
            assert_eq!(
                nx2apple::preview(settings, "PC")?.decision,
                sync_policy::Decision::Matching
            );
            assert_ne!(fs::read(&cloud)?, before);
        }
        Ok(())
    }

    #[test]
    fn nx2apple_auto_send_requires_a_common_unchanged_cloud_copy() -> Result<()> {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            for scenario in ["initial", "changed", "missing"] {
                let mut harness = Harness::new(None, None)?;
                let fixture = if scenario == "initial" {
                    let fixture = nx2apple_managed_fixture(&mut harness.left, game)?;
                    harness.left.command(Command::SetNx2AppleFolder {
                        game,
                        path: fixture
                            .settings
                            .cloud_dir
                            .clone()
                            .context("Missing cloud folder")?,
                    })?;
                    harness.pump_until(|h| !h.left.nx2apple_busy())?;
                    fixture
                } else {
                    nx2apple_shared_fixture(&mut harness, game)?
                };
                let cloud = fixture
                    .settings
                    .cloud_dir
                    .as_ref()
                    .context("Missing cloud folder")?
                    .join("save.dmsync");
                if scenario != "initial" {
                    change_nx2apple_pc_save(&mut harness.left, game, 8)?;
                    if scenario == "changed" {
                        fixture.cloud(9)?;
                    } else {
                        fs::remove_file(&cloud)?;
                    }
                }
                let before = if cloud.try_exists()? {
                    Some(fs::read(&cloud)?)
                } else {
                    None
                };
                let start = Instant::now();
                harness.left.nx2apple_tick(start)?;
                harness.left.nx2apple_tick(start + Duration::from_secs(2))?;
                harness.pump_until(|h| !h.left.nx2apple_busy())?;
                harness.left.command(Command::SyncNx2AppleNow(game))?;
                harness.pump_until(|h| !h.left.nx2apple_busy())?;
                assert_eq!(cloud.try_exists()?, before.is_some());
                if let Some(before) = before {
                    assert_eq!(fs::read(&cloud)?, before);
                }
                let state = harness.left.nx2apple_state(game);
                assert!(state.preview.is_some());
                if scenario == "initial" {
                    assert!(state.message.contains("First sync needs your choice"));
                    assert!(harness.left.settings.nx2apple_settings(game).base.is_none());
                } else if scenario == "changed" {
                    assert_eq!(
                        state.preview.as_ref().context("Missing conflict")?.decision,
                        sync_policy::Decision::Conflict
                    );
                } else {
                    assert!(state.message.contains("cloud save no longer matches"));
                }
                let audit = fs::read_to_string(harness.left.root.join("logs").join("audit.jsonl"))?;
                assert!(!audit.contains("\"action\":\"nx2apple-auto-export\""));
            }
        }
        Ok(())
    }

    #[test]
    fn nx2apple_auto_send_reports_cloud_failures_and_retries_without_a_new_pc_save() -> Result<()> {
        let game = nx2apple::Game::Totk;
        let mut harness = Harness::new(None, None)?;
        let fixture = nx2apple_shared_fixture(&mut harness, game)?;
        change_nx2apple_pc_save(&mut harness.left, game, 8)?;
        let cloud = fixture
            .settings
            .cloud_dir
            .as_ref()
            .context("Missing cloud folder")?
            .join("save.dmsync");
        fs::write(&cloud, b"incomplete iCloud download")?;
        let start = Instant::now();
        harness.left.nx2apple_tick(start)?;
        harness.left.nx2apple_tick(start + Duration::from_secs(2))?;
        let Err(error) = harness.pump_until(|h| !h.left.nx2apple_busy()) else {
            bail!("A corrupt cloud save was reported as a successful automatic check")
        };
        harness.left.report(error);
        assert!(harness.left.error.is_some());
        assert!(!harness.left.nx2apple_busy());
        harness
            .left
            .nx2apple_tick(start + Duration::from_secs(10))?;
        assert!(!harness.left.nx2apple_busy());
        assert_eq!(fs::read(&cloud)?, b"incomplete iCloud download");
        fixture.cloud(7)?;
        harness
            .left
            .nx2apple_tick(start + Duration::from_secs(40))?;
        harness
            .left
            .nx2apple_tick(start + Duration::from_secs(42))?;
        harness.pump_until(|h| !h.left.nx2apple_busy())?;
        assert!(harness.left.error.is_none());
        assert_eq!(
            nx2apple::preview(harness.left.settings.nx2apple_settings(game), "PC")?.decision,
            sync_policy::Decision::Matching
        );
        Ok(())
    }

    #[test]
    fn nx2apple_folder_pairing_sync_and_unpair_preserve_pc_trust_and_require_consent() -> Result<()>
    {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let mut harness = Harness::new(Some(variant(1)), Some(variant(1)))?;
            let fixture = nx2apple_managed_fixture(&mut harness.left, game)?;
            let engine = &mut harness.left;
            let peer = engine
                .settings
                .peer
                .as_ref()
                .map(|peer| peer.public_key.clone());
            let network = engine.settings.network.clone();
            let pc_base = engine.settings.sync_base.clone();
            let other_game = if game == nx2apple::Game::Longshot {
                nx2apple::Game::Totk
            } else {
                nx2apple::Game::Longshot
            };
            let other_settings =
                serde_json::to_value(engine.settings.nx2apple_settings(other_game))?;
            assert!(
                engine
                    .command(Command::SetNx2AppleEnabled {
                        game,
                        enabled: true
                    })
                    .is_err()
            );
            engine.command(Command::SetNx2AppleFolder {
                game,
                path: fixture
                    .settings
                    .cloud_dir
                    .clone()
                    .context("Missing cloud folder")?,
            })?;
            assert!(engine.nx2apple_busy() && engine.native_channel(game.id())?.status.updating);
            assert!(engine.command(Command::Shutdown).is_err());
            harness.pump_until(|harness| !harness.left.nx2apple_busy())?;
            let engine = &mut harness.left;
            let settings = engine.settings.nx2apple_settings(game);
            assert!(
                settings.enabled
                    && settings.automatic_paths
                    && settings.auto_export
                    && settings.configured()
            );
            assert_eq!(settings.game_dir, fixture.settings.game_dir);
            assert_eq!(settings.user_dir, fixture.settings.user_dir);
            let backups = settings
                .backup_dir
                .clone()
                .context("Missing automatic backup path")?;
            assert!(backups.starts_with(engine.root.join("nx2apple-backups")));
            assert!(!backups.try_exists()?);
            engine.native_channel(game.id())?.status.remote_running = true;
            assert!(engine.command(Command::PreviewNx2Apple(game)).is_err());
            engine.native_channel(game.id())?.status.remote_running = false;
            let expected = harness
                .left
                .nx2apple_state(game)
                .preview
                .clone()
                .context("Missing NX2Apple preview")?;
            assert!(
                harness
                    .left
                    .command(Command::SyncNx2Apple {
                        game,
                        expected: Box::new(expected.clone()),
                        direction: nx2apple::Direction::ToCloud,
                        approved: false,
                    })
                    .is_err()
            );
            harness.left.command(Command::SyncNx2Apple {
                game,
                expected: Box::new(expected),
                direction: nx2apple::Direction::ToCloud,
                approved: true,
            })?;
            harness.pump_until(|harness| !harness.left.nx2apple_busy())?;
            assert!(!harness.left.native_channel(game.id())?.status.updating);
            assert!(
                fixture
                    .settings
                    .cloud_dir
                    .as_ref()
                    .context("Missing cloud folder")?
                    .join("save.dmsync")
                    .is_file()
            );
            let stored = Settings::load(&harness.left.root)?;
            assert!(
                stored.nx2apple_settings(game).enabled
                    && stored.nx2apple_settings(game).base.is_some()
            );
            assert!(backups.is_dir());
            assert_eq!(
                serde_json::to_value(stored.nx2apple_settings(other_game))?,
                other_settings
            );
            assert_eq!(
                stored.peer.as_ref().map(|peer| peer.public_key.clone()),
                peer
            );
            assert_eq!(stored.network, network);
            assert_eq!(stored.sync_base, pc_base);
            harness.left.command(Command::SetNx2AppleEnabled {
                game,
                enabled: false,
            })?;
            let stored = Settings::load(&harness.left.root)?;
            assert!(
                !stored.nx2apple_settings(game).enabled
                    && stored.nx2apple_settings(game).base.is_none()
            );
            assert!(stored.nx2apple_settings(game).configured());
            assert_eq!(
                stored.peer.as_ref().map(|peer| peer.public_key.clone()),
                peer
            );
        }
        Ok(())
    }

    #[test]
    fn nx2apple_automatic_paths_follow_the_selected_game_and_reject_old_approvals() -> Result<()> {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let mut harness = Harness::new(None, None)?;
            let fixture = nx2apple_managed_fixture(&mut harness.left, game)?;
            let cloud = fixture
                .settings
                .cloud_dir
                .clone()
                .context("Missing cloud folder")?;
            harness.left.command(Command::SetNx2AppleFolder {
                game,
                path: cloud.clone(),
            })?;
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            let expected = harness
                .left
                .nx2apple_state(game)
                .preview
                .clone()
                .context("Missing preview")?;
            let before = fs::read(cloud.join("save.dmsync"))?;
            let updated = fixture.temp.path().join("updated-game");
            fs::rename(
                fixture
                    .settings
                    .game_dir
                    .as_ref()
                    .context("Missing game folder")?,
                &updated,
            )?;
            harness
                .left
                .native_channel(game.id())?
                .set_executable(&game.native().executable(&updated)?)?;
            assert!(
                harness
                    .left
                    .command(Command::SyncNx2Apple {
                        game,
                        expected: Box::new(expected),
                        direction: nx2apple::Direction::ToCloud,
                        approved: true,
                    })
                    .is_err()
            );
            assert!(!harness.left.nx2apple_busy());
            assert!(harness.left.nx2apple_state(game).preview.is_none());
            let stored = Settings::load(&harness.left.root)?;
            let settings = stored.nx2apple_settings(game);
            assert!(settings.enabled && settings.automatic_paths);
            assert_eq!(settings.game_dir.as_ref(), Some(&updated));
            assert_eq!(
                settings.user_dir,
                Some(updated.join(game.native().profile_name()))
            );
            assert_eq!(settings.cloud_dir.as_ref(), Some(&cloud));
            assert!(
                !settings
                    .backup_dir
                    .as_ref()
                    .context("Missing backup path")?
                    .try_exists()?
            );
            assert_eq!(fs::read(cloud.join("save.dmsync"))?, before);
            harness.left.command(Command::PreviewNx2Apple(game))?;
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            assert!(harness.left.nx2apple_state(game).preview.is_some());
        }
        Ok(())
    }

    #[test]
    fn nx2apple_first_receive_creates_automatic_profile_and_backups_only_after_approval()
    -> Result<()> {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let mut harness = Harness::new(None, None)?;
            let fixture = nx2apple_managed_fixture(&mut harness.left, game)?;
            let profile = fixture
                .settings
                .user_dir
                .as_ref()
                .context("Missing profile")?;
            fs::remove_dir_all(profile)?;
            harness.left.command(Command::SetNx2AppleFolder {
                game,
                path: fixture
                    .settings
                    .cloud_dir
                    .clone()
                    .context("Missing cloud folder")?,
            })?;
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            let backups = harness
                .left
                .settings
                .nx2apple_settings(game)
                .backup_dir
                .clone()
                .context("Missing backup path")?;
            assert!(!profile.try_exists()? && !backups.try_exists()?);
            let expected = harness
                .left
                .nx2apple_state(game)
                .preview
                .clone()
                .context("Missing preview")?;
            assert_eq!(expected.decision, sync_policy::Decision::Receive);
            assert!(
                harness
                    .left
                    .command(Command::SyncNx2Apple {
                        game,
                        expected: Box::new(expected.clone()),
                        direction: nx2apple::Direction::ToGame,
                        approved: false,
                    })
                    .is_err()
            );
            assert!(!profile.try_exists()? && !backups.try_exists()?);
            harness.left.command(Command::SyncNx2Apple {
                game,
                expected: Box::new(expected),
                direction: nx2apple::Direction::ToGame,
                approved: true,
            })?;
            harness.pump_until(|h| !h.left.nx2apple_busy())?;
            let account = game
                .native()
                .account(profile)?
                .context("Missing local account")?;
            assert_eq!(
                fs::read(
                    profile
                        .join("save")
                        .join(format!("{:032x}", u128::from_le_bytes(account)))
                        .join("slot_05")
                        .join("progress.sav")
                )?,
                [9, 5, 1, 2]
            );
            assert!(backups.is_dir());
        }
        Ok(())
    }

    #[test]
    fn nx2apple_interrupted_import_blocks_oot_after_restart_but_allows_quitting() -> Result<()> {
        for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
            let harness = Harness::new(Some(variant(1)), Some(variant(1)))?;
            let fixture = nx2apple::tests::Fixture::for_game(game, 7)?;
            let recovery = fixture
                .settings
                .user_dir
                .as_ref()
                .context("Missing user folder")?
                .join(".nx2apple-recovery-fixture");
            fs::create_dir(&recovery)?;
            fs::write(recovery.join("retained-save"), b"recovery bytes")?;
            let mut settings = harness.left.settings.clone();
            *settings.nx2apple_settings_mut(game) = fixture.settings.clone();
            settings.persist(&harness.left.root)?;
            let settings = Settings::load(&harness.left.root)?;
            let (sender, _receiver) = bounded(16);
            let view = Arc::new(Mutex::new(initial_snapshot(
                &settings,
                &harness.left.identity.public,
            )));
            let mut restarted = Engine::new(
                harness.left.root.clone(),
                settings,
                harness.left.default_profile.clone(),
                harness.left.identity.clone(),
                Audit::new(&harness.left.root)?,
                sender,
                view,
            );
            assert!(
                restarted.nx2apple_state(game).recovery_pending
                    && restarted.native_channel(game.id())?.status.updating
            );
            assert!(restarted.command(Command::PreviewNx2Apple(game)).is_err());
            assert!(
                restarted
                    .command(Command::SetNx2AppleEnabled {
                        game,
                        enabled: false
                    })
                    .is_err()
            );
            restarted.command(Command::Shutdown)?;
            assert!(restarted.shutdown);
            assert_eq!(fs::read(recovery.join("retained-save"))?, b"recovery bytes");
        }
        Ok(())
    }

    fn variant(marker: u8) -> Vec<u8> {
        let mut bytes = save_location::tests::stock_save("GZ2E");
        bytes[0x100] = marker;
        bytes
    }

    fn fork_harness() -> Result<Harness> {
        let mut left = save_data::tests::populated(true)?;
        left[8..40].fill(0);
        left[8..16].copy_from_slice(b"gczelda2");
        let mut right = left.clone();
        for offset in [0x4048, 0x6048] {
            right[offset + 4..offset + 6].copy_from_slice(&456_u16.to_be_bytes());
        }
        files::tests::reseal(&mut right)?;
        let mut harness = Harness::new(Some(left), Some(right))?;
        harness.pair()?;
        harness.left.sync_tick()?;
        harness.pump_until(|harness| harness.left.remote_preview.is_some())?;
        Ok(harness)
    }

    #[test]
    fn fork_preview_preserves_both_branches_without_overwriting() -> Result<()> {
        let harness = fork_harness()?;
        let conflict = harness.left.save_conflict().context("Missing conflict")?;
        assert_eq!(
            harness
                .left
                .local_save
                .as_ref()
                .context("Missing local summary")?
                .slots[0]
                .rupees,
            321
        );
        assert_eq!(
            conflict.remote.context("Missing partner summary")?.slots[0].rupees,
            456
        );
        assert!(harness.left.pending_save.is_none());
        let history = harness.left.history.as_ref().context("Missing history")?;
        for hash in [&conflict.local_hash, &conflict.remote_hash] {
            let id = history
                .find_hash(hash)?
                .context("Branch was not preserved")?;
            assert_eq!(files::sha256(&history.read(&id)?), *hash);
        }
        assert_eq!(
            harness.left.current_hash()?.as_ref(),
            Some(&conflict.local_hash)
        );
        Ok(())
    }

    #[test]
    fn fork_selecting_partner_reconciles_locally_and_retains_original() -> Result<()> {
        let mut harness = fork_harness()?;
        let conflict = harness.left.save_conflict().context("Missing conflict")?;
        harness
            .left
            .resolve_conflict(&conflict.local_hash, &conflict.remote_hash, true)?;
        harness.pump_until(|harness| {
            harness
                .right
                .remote
                .as_ref()
                .is_some_and(|remote| remote.hash == harness.right.local_hash)
        })?;
        harness.right.sync_tick()?;
        assert_eq!(harness.left.current_hash()?, harness.right.current_hash()?);
        assert!(harness.left.save_conflict().is_none());
        let history = harness.left.history.as_ref().context("Missing history")?;
        assert!(history.find_hash(&conflict.local_hash)?.is_some());
        assert!(history.page(None)?.entries[0].merge_parent.is_some());
        Ok(())
    }

    #[test]
    fn fork_selecting_local_still_requires_partner_consent() -> Result<()> {
        let mut harness = fork_harness()?;
        let conflict = harness.left.save_conflict().context("Missing conflict")?;
        harness
            .left
            .resolve_conflict(&conflict.local_hash, &conflict.remote_hash, false)?;
        harness.pump_until(|harness| harness.right.pending_save.is_some())?;
        assert_eq!(
            harness.right.current_hash()?.as_ref(),
            Some(&conflict.remote_hash)
        );
        harness.right.command(Command::AcceptSave(true))?;
        harness.pump_until(|harness| harness.left.sent_save.is_none())?;
        assert_eq!(
            harness.right.current_hash()?.as_ref(),
            Some(&conflict.local_hash)
        );
        assert!(harness.left.history_page.entries[0].merge_parent.is_some());
        Ok(())
    }

    #[test]
    fn fork_can_continue_local_play_without_matching_or_replacing_partner() -> Result<()> {
        let mut harness = fork_harness()?;
        let before = harness.right.current_hash()?;
        let executable = harness.left.root.join("dusklight.exe");
        fs::write(&executable, b"Not an executable")?;
        harness.left.settings.game_exe = Some(executable);
        let expected = harness.left.local_hash.clone();
        let error = harness
            .left
            .command(Command::ContinueLocal { expected })
            .err()
            .context("Invalid executable accepted")?;
        assert!(
            format!("{error:#}").contains("Launching Dusklight"),
            "{error:#}"
        );
        assert!(harness.left.settings.play_lock.is_none());
        assert!(harness.left.sent_save.is_none());
        assert_eq!(harness.right.current_hash()?, before);
        Ok(())
    }

    #[test]
    fn fork_with_completed_online_lease_does_not_deadlock_reconciliation() -> Result<()> {
        let mut harness = fork_harness()?;
        let lease = PlayLock {
            owner: harness.left.identity.public.clone(),
            token: token(),
        };
        harness.left.managed_token = Some(lease.token.clone());
        harness.left.settings.play_lock = Some(lease.clone());
        harness.right.settings.play_lock = Some(lease);
        harness.left.sync_tick()?;
        harness.pump_until(|harness| harness.right.settings.play_lock.is_none())?;
        assert!(harness.left.settings.play_lock.is_none());
        assert!(harness.left.save_conflict().is_some());
        Ok(())
    }

    #[test]
    fn fork_progress_refreshes_only_after_a_stable_valid_autosave() -> Result<()> {
        let mut harness = fork_harness()?;
        harness.left.game_running = true;
        let path = harness
            .left
            .settings
            .save_file
            .clone()
            .context("Missing save")?;
        let mut bytes = files::read_save(&path)?;
        for offset in [0x4048, 0x6048] {
            bytes[offset + 4..offset + 6].copy_from_slice(&777_u16.to_be_bytes());
        }
        files::tests::reseal(&mut bytes)?;
        files::atomic_write(&path, &bytes)?;
        harness.left.snapshot_tick()?;
        assert_eq!(
            harness
                .left
                .local_save
                .as_ref()
                .context("Missing progress")?
                .slots[0]
                .rupees,
            321
        );
        harness
            .left
            .history_candidate
            .as_mut()
            .context("Missing candidate")?
            .1 = Instant::now() - Duration::from_secs(2);
        harness.left.snapshot_tick()?;
        assert_eq!(
            harness
                .left
                .local_save
                .as_ref()
                .context("Missing progress")?
                .slots[0]
                .rupees,
            777
        );
        assert!(harness.left.sent_save.is_none());
        Ok(())
    }

    #[test]
    fn fork_automatic_offer_with_disagreeing_bases_requires_consent() -> Result<()> {
        let mut harness = Harness::new(Some(variant(2)), Some(variant(3)))?;
        harness.pair()?;
        let original = harness.right.current_hash()?;
        harness.left.settings.sync_base = original.clone();
        harness.right.settings.sync_base = Some(files::sha256(&variant(1)));
        harness.left.sync_tick()?;
        harness.pump_until(|harness| harness.right.pending_save.is_some())?;
        assert_eq!(harness.right.current_hash()?, original);
        assert!(harness.right.save_conflict().is_some());
        Ok(())
    }

    #[test]
    fn fork_stale_comparison_or_running_game_never_replaces_a_save() -> Result<()> {
        let mut harness = fork_harness()?;
        let conflict = harness.left.save_conflict().context("Missing conflict")?;
        harness.left.process = ProcessMonitor::for_test(true);
        assert!(
            harness
                .left
                .resolve_conflict(&conflict.local_hash, &conflict.remote_hash, true)
                .is_err()
        );
        assert_eq!(
            harness.left.current_hash()?.as_ref(),
            Some(&conflict.local_hash)
        );
        harness.left.process = ProcessMonitor::for_test(false);
        let path = harness
            .left
            .settings
            .save_file
            .clone()
            .context("Missing save")?;
        let mut changed = files::read_save(&path)?;
        changed[0x100] ^= 1;
        files::atomic_write(&path, &changed)?;
        assert!(
            harness
                .left
                .resolve_conflict(&conflict.local_hash, &conflict.remote_hash, true)
                .is_err()
        );
        assert_eq!(files::read_save(&path)?, changed);
        Ok(())
    }

    #[test]
    fn offline_launch_needs_no_peer_or_network_and_failure_leaves_no_lock() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let engine = &mut harness.left;
        engine.disconnect("Offline launch test");
        engine.network = None;
        engine.settings.peer = None;
        let executable = engine.root.join("dusklight.exe");
        fs::write(&executable, b"Not an executable")?;
        engine.settings.game_exe = Some(executable);
        let error = engine
            .request_launch()
            .err()
            .context("Invalid executable was accepted")?;
        assert!(
            format!("{error:#}").contains("Launching Dusklight"),
            "{error:#}"
        );
        assert!(engine.settings.play_lock.is_none());
        assert!(engine.managed_token.is_none());
        assert!(engine.launch_pending.is_none());
        assert!(engine.child.is_none());
        Ok(())
    }

    #[test]
    fn offline_completion_releases_only_the_finished_local_session() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), Some(variant(1)))?;
        let lease = token();
        let owner = harness.left.identity.public.clone();
        harness.left.settings.play_lock = Some(PlayLock {
            owner: owner.clone(),
            token: lease.clone(),
        });
        harness.left.managed_token = Some(lease.clone());
        harness.right.settings.play_lock = Some(PlayLock {
            owner,
            token: lease,
        });
        harness.left.disconnect("Connection lost during play");
        harness.left.game_running = true;
        harness.left.sync_tick()?;
        assert!(harness.left.settings.play_lock.is_some());
        harness.left.game_running = false;
        harness.left.stable = 0;
        harness.left.sync_tick()?;
        assert!(harness.left.settings.play_lock.is_some());
        harness.left.stable = 2;
        harness.left.sync_tick()?;
        assert!(harness.left.settings.play_lock.is_none());
        assert!(harness.left.managed_token.is_none());
        harness.right.authenticated_event(Event::State {
            hash: harness.left.local_hash.clone(),
            save_ready: true,
            game: false,
            lock: None,
        })?;
        assert!(harness.right.settings.play_lock.is_none());
        Ok(())
    }

    fn native_variant(marker: u8) -> Vec<u8> {
        let mut bytes = files::fixture_native_save();
        bytes[8..40].fill(0);
        bytes[8..16].copy_from_slice(b"gczelda2");
        bytes[0x100] = marker;
        bytes
    }

    fn use_raw_card(engine: &mut Engine, save: Option<&[u8]>) -> Result<PathBuf> {
        fs::create_dir_all(&engine.default_profile)?;
        let path = engine.default_profile.join("MemoryCardA.USA.raw");
        fs::write(&path, crate::raw_card::tests::empty())?;
        if let Some(bytes) = save {
            files::write_save(&path, bytes, None)?;
        }
        files::atomic_write(
            &engine.default_profile.join("config.json"),
            &serde_json::to_vec(
                &serde_json::json!({"backend.cardFileType":0,"video.enableVsync":false}),
            )?,
        )?;
        engine.refresh_save()?;
        engine.stable_since = Instant::now() - Duration::from_secs(2);
        engine.refresh_save()?;
        Ok(path)
    }

    impl Harness {
        fn new(left_save: Option<Vec<u8>>, right_save: Option<Vec<u8>>) -> Result<Self> {
            let directory = tempfile::tempdir()?;
            let mut engines = Vec::new();
            let mut receivers = Vec::new();
            for (name, address, save) in [
                ("Alice", "192.168.10.2", left_save),
                ("Bob", "192.168.10.3", right_save),
            ] {
                let root = directory.path().join(name);
                fs::create_dir(&root)?;
                let network = Network::from_parts(
                    address.parse()?,
                    24,
                    "192.168.10.1".parse()?,
                    "02-AA-BB-CC-DD-EE",
                    "Test adapter".into(),
                )?;
                let profile = root.join("Dusklight");
                let path = match &save {
                    Some(bytes) => {
                        save_location::path_for_identity(&profile, &files::validate_save(bytes)?)?
                    }
                    None => save_location::discover(&profile)?,
                };
                if let Some(bytes) = save {
                    save_location::prepare(&path)?;
                    files::atomic_write(&path, &bytes)?;
                }
                let settings = Settings {
                    name: name.into(),
                    startup: false,
                    network: Some(network.fingerprint.clone()),
                    save_file: Some(path),
                    ..Settings::default()
                };
                settings.persist(&root)?;
                let identity = Arc::new(Identity::load(&root)?);
                let audit = Audit::new(&root)?;
                let (sender, receiver) = bounded(128);
                let view = Arc::new(Mutex::new(initial_snapshot(&settings, &identity.public)));
                let mut engine =
                    Engine::new(root, settings, profile, identity, audit, sender, view);
                engine.totk = totk::Channel::new(
                    engine.root.join("totk-transfers"),
                    Ok(engine.root.join("TotKRecomp")),
                );
                engine.triforce = totk::Channel::for_game(
                    engine.root.join("triforce-transfers"),
                    Ok(engine.root.join("Triforce")),
                    crate::native::Game::Triforce,
                );
                engine
                    .triforce
                    .identify(&engine.identity.public, engine.audit.username());
                engine
                    .totk
                    .identify(&engine.identity.public, engine.audit.username());
                engine.network = Some(network);
                engine.last_verified = Instant::now();
                engine.process = ProcessMonitor::for_test(false);
                engine.pairing_until = Some(Instant::now() + Duration::from_secs(120));
                engine.refresh_save()?;
                engine.stable_since = Instant::now() - Duration::from_secs(2);
                engine.refresh_save()?;
                engines.push(engine);
                receivers.push(receiver);
            }
            let right = engines.pop().context("Missing right test engine")?;
            let left = engines.pop().context("Missing left test engine")?;
            let right_rx = receivers.pop().context("Missing right test inbox")?;
            let left_rx = receivers.pop().context("Missing left test inbox")?;
            let mut harness = Self {
                left,
                right,
                left_rx,
                right_rx,
                _directory: directory,
            };
            harness.attach()?;
            harness.pump_until(|h| {
                h.left.link.as_ref().is_some_and(|l| l.name.is_some())
                    && h.right.link.as_ref().is_some_and(|l| l.name.is_some())
            })?;
            Ok(harness)
        }

        fn attach(&mut self) -> Result<()> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let address = listener.local_addr()?;
            let right_private = self.right.identity.private_key().to_vec();
            let network = self
                .left
                .network
                .as_ref()
                .context("Missing test LAN")?
                .fingerprint
                .clone();
            let remote_network = network.clone();
            let worker = thread::spawn(move || -> Result<Handshake> {
                let (stream, _) = listener.accept()?;
                // Accepted Winsock sockets inherit the listener's nonblocking mode.
                stream.set_nonblocking(true)?;
                protocol::handshake(stream, &right_private, &remote_network, false)
            });
            let left_session = protocol::handshake(
                TcpStream::connect(address)?,
                self.left.identity.private_key(),
                &network,
                true,
            )?;
            let right_session = worker
                .join()
                .map_err(|_| anyhow::anyhow!("Test handshake panicked"))??;
            ensure!(
                left_session.comparison_code == right_session.comparison_code,
                "Comparison codes differ"
            );
            self.left.last_verified = Instant::now();
            self.right.last_verified = Instant::now();
            self.left.establish(
                rand::random(),
                left_session,
                Some(self.right.identity.public.clone()),
            )?;
            self.right.establish(
                rand::random(),
                right_session,
                Some(self.left.identity.public.clone()),
            )?;
            self.left
                .link
                .as_mut()
                .context("Missing test link")?
                .game_channels = true;
            self.right
                .link
                .as_mut()
                .context("Missing test link")?
                .game_channels = true;
            Ok(())
        }

        fn pump_until(&mut self, predicate: impl Fn(&Self) -> bool) -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                for _ in 0..128 {
                    let Ok(input) = self.left_rx.try_recv() else {
                        break;
                    };
                    self.left.input(input)?;
                }
                for _ in 0..128 {
                    let Ok(input) = self.right_rx.try_recv() else {
                        break;
                    };
                    self.right.input(input)?;
                }
                if predicate(self) {
                    return Ok(());
                }
                ensure!(
                    Instant::now() < deadline,
                    "Timed out waiting for two-device protocol transition: left={}, right={}, left_error={:?}, right_error={:?}",
                    self.left.message,
                    self.right.message,
                    self.left.error,
                    self.right.error,
                );
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn pair(&mut self) -> Result<()> {
            self.left.command(Command::ApprovePairing)?;
            self.pump_until(|h| h.right.link.as_ref().is_some_and(|l| l.remote_approved))?;
            ensure!(
                self.left.settings.peer.is_none() && self.right.settings.peer.is_none(),
                "One-sided approval established trust"
            );
            self.right.command(Command::ApprovePairing)?;
            self.pump_until(|h| {
                h.left.ready()
                    && h.right.ready()
                    && h.left.remote.is_some()
                    && h.right.remote.is_some()
            })
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.left.disconnect("Test completed");
            self.right.disconnect("Test completed");
        }
    }

    #[test]
    fn encrypted_triforce_sync_requires_peer_support_and_consent_and_keeps_other_games_separate()
    -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), Some(variant(1)))?;
        harness.pair()?;
        let left_install = harness.left.root.join("Triforce");
        let right_install = harness.right.root.join("Triforce");
        for install in [&left_install, &right_install] {
            fs::create_dir_all(install.join("user"))?;
            fs::write(install.join("Triforce.exe"), b"fixture, never executed")?;
            fs::write(install.join("image.bin"), b"synthetic game marker")?;
            fs::create_dir(install.join("romfs"))?;
        }
        triforce::tests::seed(&left_install.join("user"), 7)?;
        let left_save = harness.left.current_hash()?;
        let right_save = harness.right.current_hash()?;
        assert!(
            harness
                .left
                .command(Command::Native {
                    game: protocol::GameId::Triforce,
                    command: NativeCommand::Send,
                })
                .is_err()
        );
        assert!(triforce::snapshot(&right_install.join("user"))?.is_none());
        harness
            .left
            .link
            .as_mut()
            .context("Missing left link")?
            .triforce_channels = true;
        harness
            .right
            .link
            .as_mut()
            .context("Missing right link")?
            .triforce_channels = true;
        harness.left.command(Command::Native {
            game: protocol::GameId::Triforce,
            command: NativeCommand::Refresh,
        })?;
        harness.pump_until(|h| h.left.triforce.status.peer_checked)?;
        harness.left.command(Command::Native {
            game: protocol::GameId::Triforce,
            command: NativeCommand::Send,
        })?;
        harness.pump_until(|h| h.right.triforce.status.pending)?;
        assert!(triforce::snapshot(&right_install.join("user"))?.is_none());
        harness.right.command(Command::Native {
            game: protocol::GameId::Triforce,
            command: NativeCommand::Accept(true),
        })?;
        harness.pump_until(|h| !h.left.triforce.status.busy && !h.right.triforce.status.busy)?;
        assert_eq!(
            triforce::snapshot(&left_install.join("user"))?.map(|save| save.hash),
            triforce::snapshot(&right_install.join("user"))?.map(|save| save.hash),
        );
        assert_eq!(harness.left.current_hash()?, left_save);
        assert_eq!(harness.right.current_hash()?, right_save);
        assert!(
            !harness
                .left
                .root
                .join("totk-transfers")
                .join("session.json")
                .try_exists()?
        );
        assert!(
            !harness
                .right
                .root
                .join("totk-transfers")
                .join("session.json")
                .try_exists()?
        );
        Ok(())
    }

    #[test]
    fn encrypted_totk_transfer_requires_consent_and_leaves_dusklight_unchanged() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), Some(variant(1)))?;
        harness.pair()?;
        let left_install = harness.left.root.join("TotKRecomp");
        let right_install = harness.right.root.join("TotKRecomp");
        for install in [&left_install, &right_install] {
            fs::create_dir_all(install.join("profile"))?;
            fs::write(install.join("totk.exe"), b"fixture, never executed")?;
            fs::write(install.join("profile/account.uid"), 1_u128.to_le_bytes())?;
        }
        fs::write(
            right_install.join("profile/account.uid"),
            2_u128.to_le_bytes(),
        )?;
        let slot = left_install.join("profile/save/00000000000000000000000000000001/slot_00");
        fs::create_dir_all(&slot)?;
        fs::write(slot.join("progress.sav"), vec![7; CHUNK_SIZE * 4])?;
        harness.left.totk = totk::Channel::new(
            harness.left.root.join("totk-transfers"),
            Ok(left_install.clone()),
        );
        harness.right.totk = totk::Channel::new(
            harness.right.root.join("totk-transfers"),
            Ok(right_install.clone()),
        );
        let left_dusklight = harness.left.current_hash()?;
        let right_dusklight = harness.right.current_hash()?;
        let left_settings = fs::read(harness.left.root.join("settings.json"))?;
        let right_settings = fs::read(harness.right.root.join("settings.json"))?;
        harness.left.command(Command::RefreshTotk)?;
        harness.pump_until(|harness| harness.left.totk.status.peer_checked)?;
        harness.left.command(Command::SendTotk)?;
        harness.pump_until(|harness| harness.right.totk.status.pending)?;
        assert!(totk::snapshot(&right_install.join("profile"))?.is_none());
        harness.right.command(Command::AcceptTotk(true))?;
        harness.pump_until(|harness| {
            !harness.left.totk.status.busy && !harness.right.totk.status.busy
        })?;
        assert_eq!(
            totk::snapshot(&left_install.join("profile"))?.map(|save| save.hash),
            totk::snapshot(&right_install.join("profile"))?.map(|save| save.hash)
        );
        assert_eq!(harness.left.current_hash()?, left_dusklight);
        assert_eq!(harness.right.current_hash()?, right_dusklight);
        assert_eq!(
            fs::read(harness.left.root.join("settings.json"))?,
            left_settings
        );
        assert_eq!(
            fs::read(harness.right.root.join("settings.json"))?,
            right_settings
        );
        Ok(())
    }

    #[test]
    fn maintenance_state_never_requests_or_receives_game_data() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), Some(variant(2)))?;
        harness.pair()?;
        let before = harness.left.current_hash()?;
        harness.left.maintenance = true;
        harness.left.send_state()?;
        harness.pump_until(|harness| {
            harness
                .right
                .remote
                .as_ref()
                .is_some_and(|remote| !remote.save_ready)
        })?;
        harness.right.sync_tick()?;
        assert!(harness.right.sent_save.is_none());
        assert!(
            harness
                .left
                .authenticated_event(Event::LeaseRequest {
                    token: "a".repeat(64),
                    hash: before.clone()
                })
                .is_err()
        );
        assert_eq!(harness.left.current_hash()?, before);
        Ok(())
    }

    #[test]
    fn app_update_opt_out_and_network_failures_do_not_change_save_settings() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        let original = fs::read(h.left.root.join("settings.json"))?;
        h.left.command(Command::SetAutoUpdateChecks(false))?;
        assert!(!self_update::load_enabled(&h.left.root)?);
        assert_eq!(fs::read(h.left.root.join("settings.json"))?, original);
        h.left.input(Input::SelfUpdateChecked(Err(anyhow::anyhow!(
            "simulated offline connection"
        ))))?;
        assert!(
            h.left
                .self_updates
                .error
                .as_ref()
                .is_some_and(|error| error.contains("offline"))
        );
        assert!(
            h.left.error.is_none(),
            "App update metadata failures must not fail LAN syncing"
        );
        assert!(!h.left.self_updates.available());
        Ok(())
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn totk_release_checks_and_failed_updates_leave_dusklight_unchanged() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let settings = fs::read(harness.left.root.join("settings.json"))?;
        let save = harness.left.current_hash()?;
        harness.left.totk = totk::Channel::new(
            harness.left.root.join("totk-test"),
            Ok(harness.left.root.join("game-test")),
        );
        harness.left.install_busy = true;
        harness.left.input(Input::ReleaseChecked {
            game: protocol::GameId::Totk,
            result: install::tests::totk_release_fixture(),
        })?;
        assert!(harness.left.latest_totk_release.is_some());
        assert!(harness.left.latest_release.is_none());
        assert!(!harness.left.install_busy);
        harness.left.install_busy = true;
        harness.left.totk.status.updating = true;
        let error = harness
            .left
            .input(Input::TotkUpdated(Err(anyhow::anyhow!(
                "simulated setup failure"
            ))))
            .err()
            .context("A failed update was reported as successful")?;
        assert!(format!("{error:#}").contains("simulated setup failure"));
        assert!(!harness.left.install_busy);
        assert!(!harness.left.totk.status.updating);
        assert_eq!(fs::read(harness.left.root.join("settings.json"))?, settings);
        assert_eq!(harness.left.current_hash()?, save);
        Ok(())
    }

    #[test]
    fn sdk_completion_rechecks_tools_reports_restarts_and_does_not_cancel_installers() -> Result<()>
    {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let setup = source_build::SdkSetup::VisualStudio;
        for (ready, reboot_required) in [(false, false), (true, false), (false, true)] {
            harness.left.source.game = Some(protocol::GameId::Totk);
            harness.left.source.busy = true;
            harness.left.install_busy = true;
            harness.left.source.sdk_setup = Some(setup);
            harness.left.source.log = Some(harness.left.root.join("synthetic-sdk.log"));
            assert!(harness.left.command(Command::CancelSource).is_err());
            assert!(!harness.left.source_cancel.load(Ordering::Acquire));
            let result = harness.left.input(Input::SourceSdkReady {
                game: protocol::GameId::Totk,
                setup,
                result: Ok((
                    source_build::SdkOutcome { reboot_required },
                    vec![source_build::Prerequisite {
                        name: "Synthetic C++ tools and SDK",
                        ready,
                        url: "https://visualstudio.microsoft.com/downloads/",
                        setup: Some(setup),
                        detail: None,
                    }],
                )),
            });
            assert_eq!(result.is_ok(), ready || reboot_required);
            assert!(!harness.left.source.busy && !harness.left.install_busy);
            assert!(harness.left.source.sdk_setup.is_none());
            assert_eq!(harness.left.source.prerequisites[0].ready, ready);
            if reboot_required {
                assert!(harness.left.source.message.contains("Restart Windows"));
            } else if !ready {
                assert!(
                    harness
                        .left
                        .source
                        .error
                        .as_ref()
                        .is_some_and(|error| error.contains("required tools were not found"))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn oot_selection_persists_each_install_and_invalidates_previous_source_approval() -> Result<()>
    {
        let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
        let triforce = h.left.root.join("Triforce");
        let longshot = h.left.root.join("Longshot");
        for (root, executable) in [(&triforce, "Triforce.exe"), (&longshot, "longshot.exe")] {
            fs::create_dir_all(root.join("romfs"))?;
            fs::write(root.join("image.bin"), b"synthetic game data")?;
            fs::write(root.join(executable), b"fixture, never executed")?;
        }
        crate::triforce::tests::seed(&triforce.join("user"), 7)?;
        h.left.triforce.refresh()?;
        h.left.source.preferences.longshot_install = Some(longshot.clone());
        h.left.source.plan = Some(source_build::Plan {
            game: protocol::GameId::Triforce,
            oot_project: source_build::OotProject::Triforce,
            tag: "v1.0.0".into(),
            commit: "a".repeat(40),
            review_url: String::new(),
        });
        h.left.command(Command::SelectOotProject(
            source_build::OotProject::Longshot,
        ))?;
        assert!(h.left.source.plan.is_none());
        assert_eq!(h.left.triforce.executable()?, longshot.join("longshot.exe"));
        let saved = source_build::Preferences::load(&h.left.root)?;
        assert_eq!(
            saved.triforce.oot_project,
            source_build::OotProject::Longshot
        );
        assert_eq!(saved.triforce_install, Some(triforce.clone()));
        assert_eq!(saved.longshot_install, Some(longshot.clone()));
        let mut wrong = saved.triforce.clone();
        wrong.oot_project = source_build::OotProject::Triforce;
        assert!(
            h.left
                .command(Command::SetSourcePreference {
                    game: protocol::GameId::Triforce,
                    preference: wrong,
                })
                .is_err()
        );
        h.left.command(Command::ResetSourcePreferences)?;
        assert_eq!(
            h.left.source.preferences.triforce.oot_project,
            source_build::OotProject::Longshot
        );
        assert!(
            h.left
                .command(Command::SelectOotProject(
                    source_build::OotProject::Triforce,
                ))
                .is_err()
        );
        assert_eq!(h.left.triforce.executable()?, longshot.join("longshot.exe"));
        assert_eq!(
            crate::triforce::snapshot(&triforce.join("user"))?.map(|save| save.hash),
            crate::triforce::snapshot(&longshot.join("user"))?.map(|save| save.hash)
        );
        Ok(())
    }

    #[test]
    fn offline_oot_selection_preserves_release_but_blocks_active_reservations() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
        h.left.disconnect("Offline OOT fixture");
        h.right.disconnect("Offline OOT fixture");
        let longshot = h.left.root.join("Longshot");
        let triforce = h.left.root.join("Triforce");
        for (root, executable, marker) in [
            (&triforce, "Triforce.exe", 7),
            (&longshot, "longshot.exe", 2),
        ] {
            fs::create_dir_all(root.join("romfs"))?;
            fs::write(root.join("image.bin"), b"synthetic game data")?;
            fs::write(root.join(executable), b"fixture, never executed")?;
            crate::triforce::tests::seed(&root.join("user"), marker)?;
        }
        let source =
            crate::triforce::snapshot(&triforce.join("user"))?.context("Missing source fixture")?;
        let target =
            crate::triforce::snapshot(&longshot.join("user"))?.context("Missing target fixture")?;
        let dusklight = h.left.current_hash()?;
        let transfers = h.left.root.join("triforce-transfers");
        fs::create_dir_all(&transfers)?;
        h.left.source.preferences.longshot_install = Some(longshot.clone());
        h.left.source.preferences.triforce_install = Some(triforce.clone());
        let token = "c".repeat(64);
        for owner in [
            Some(h.left.identity.public.clone()),
            Some(h.right.identity.public.clone()),
            None,
        ] {
            let reserved = owner.is_some();
            let lock = owner.map(|owner| crate::config::PlayLock {
                owner,
                token: "d".repeat(64),
            });
            files::atomic_write(
                &transfers.join("session.json"),
                &serde_json::to_vec(&serde_json::json!({
                    "version": 1,
                    "base": source.hash,
                    "lock": lock,
                    "peer": h.right.identity.public,
                    "release": if reserved { None } else { Some(&token) },
                    "install": triforce,
                }))?,
            )?;
            h.left.triforce = totk::Channel::for_game(
                transfers.clone(),
                Ok(triforce.clone()),
                crate::native::Game::Triforce,
            );
            h.left
                .triforce
                .identify(&h.left.identity.public, h.left.audit.username());
            h.left.triforce.bind_peer(&h.right.identity.public)?;
            h.left.triforce.refresh()?;
            h.left.source.preferences.triforce.oot_project = source_build::OotProject::Triforce;
            let switched = h.left.command(Command::SelectOotProject(
                source_build::OotProject::Longshot,
            ));
            if reserved {
                assert!(switched.is_err());
                assert!(h.left.require_source_idle().is_err());
                assert_eq!(h.left.triforce.executable()?, triforce.join("Triforce.exe"));
                assert_eq!(
                    crate::triforce::snapshot(&longshot.join("user"))?.map(|save| save.hash),
                    Some(target.hash.clone())
                );
            } else {
                switched?;
                assert_eq!(h.left.triforce.executable()?, longshot.join("longshot.exe"));
                assert_eq!(
                    source_build::Preferences::load(&h.left.root)?
                        .triforce
                        .oot_project,
                    source_build::OotProject::Longshot
                );
                let persisted: serde_json::Value =
                    serde_json::from_slice(&fs::read(transfers.join("session.json"))?)?;
                assert_eq!(persisted["release"], token);
                assert_eq!(persisted["base"], source.hash);
                assert_eq!(persisted["peer"], h.right.identity.public);
                assert!(h.left.triforce.status.release_pending);
                assert_eq!(
                    crate::triforce::snapshot(&longshot.join("user"))?.map(|save| save.hash),
                    Some(source.hash.clone())
                );
                h.left.require_source_idle()?;
            }
            assert_eq!(h.left.current_hash()?, dusklight);
            assert_eq!(
                crate::triforce::snapshot(&triforce.join("user"))?.map(|save| save.hash),
                Some(source.hash.clone())
            );
        }
        Ok(())
    }

    #[test]
    fn offline_source_builds_preserve_completed_releases_through_activation_and_restart()
    -> Result<()> {
        for (native, project) in [
            (
                crate::native::Game::Totk,
                source_build::OotProject::Triforce,
            ),
            (
                crate::native::Game::Triforce,
                source_build::OotProject::Longshot,
            ),
        ] {
            let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
            h.left.disconnect("Offline source-build fixture");
            h.right.disconnect("Offline source-build fixture");
            let game = native.id();
            let previous = h.left.root.join("previous-build");
            let next = h.left.root.join("completed-build");
            let name = if native == crate::native::Game::Triforce {
                project.executable()
            } else {
                native.executable_name()
            };
            let bytes = b"synthetic source-build executable, never executed";
            for directory in [&previous, &next] {
                let profile = directory.join(native.profile_name());
                fs::create_dir_all(&profile)?;
                fs::write(directory.join(name), bytes)?;
                if native == crate::native::Game::Triforce {
                    fs::create_dir(directory.join("romfs"))?;
                    fs::write(directory.join("image.bin"), b"synthetic game data")?;
                    crate::triforce::tests::seed(&profile, 7)?;
                } else {
                    fs::write(profile.join("account.uid"), 1_u128.to_le_bytes())?;
                    let slot = profile
                        .join("save")
                        .join(format!("{:032x}", 1_u128))
                        .join("slot_00");
                    fs::create_dir_all(&slot)?;
                    fs::write(slot.join("progress.sav"), b"unchanged progress")?;
                }
            }
            let save = native
                .snapshot(&previous.join(native.profile_name()))?
                .context("Missing source-build save fixture")?;
            let dusklight = h.left.current_hash()?;
            let transfers = h.left.root.join(format!("{game:?}-transfers"));
            fs::create_dir_all(&transfers)?;
            let token = "c".repeat(64);
            let peer = h.right.identity.public.clone();
            files::atomic_write(
                &transfers.join("session.json"),
                &serde_json::to_vec(&serde_json::json!({
                    "version": 1,
                    "base": save.hash,
                    "lock": null,
                    "peer": peer,
                    "release": token,
                    "install": previous,
                }))?,
            )?;
            let mut channel =
                totk::Channel::for_game(transfers.clone(), Ok(previous.clone()), native);
            channel.identify(&h.left.identity.public, h.left.audit.username());
            channel.bind_peer(&peer)?;
            channel.refresh()?;
            *h.left.native_channel(game)? = channel;
            h.left.source.preferences.triforce.oot_project = project;
            h.left.begin_source_operation(game, true)?;
            h.left.input(Input::SourceBuilt {
                game,
                result: Ok(source_build::Built {
                    game,
                    executable: next.join(name),
                    directory: next.clone(),
                    tag: "v1.0.0-test".into(),
                    commit: "a".repeat(40),
                    sha256: files::sha256(bytes),
                    source: None,
                    log: h.left.root.join("build.log"),
                    expected_save: Some(save.hash.clone()),
                }),
            })?;
            assert_eq!(
                h.left.source.completion,
                Some(source_build::Completion::Ready(game))
            );
            assert_eq!(h.left.native_channel(game)?.executable()?, next.join(name));
            let mut restarted =
                totk::Channel::for_game(transfers.clone(), Ok(previous.clone()), native);
            assert_eq!(restarted.executable()?, next.join(name));
            assert!(restarted.status.release_pending);
            let persisted: serde_json::Value =
                serde_json::from_slice(&fs::read(transfers.join("session.json"))?)?;
            assert_eq!(persisted["release"], token);
            assert_eq!(persisted["base"], save.hash);
            assert_eq!(persisted["peer"], peer);
            restarted.handle(Event::LeaseReleased { token })?;
            assert!(!restarted.status.release_pending);
            for directory in [&previous, &next] {
                assert_eq!(
                    native
                        .snapshot(&directory.join(native.profile_name()))?
                        .map(|save| save.hash),
                    Some(save.hash.clone())
                );
            }
            assert_eq!(h.left.current_hash()?, dusklight);
        }
        Ok(())
    }

    #[test]
    fn source_build_approval_and_idle_guards_run_before_tool_or_source_execution() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let before = harness.left.current_hash()?;
        for setup in [
            source_build::SdkSetup::DotNet10,
            source_build::SdkSetup::Msys2Ucrt64,
            source_build::SdkSetup::VisualStudio,
        ] {
            let error = harness
                .left
                .command(Command::InstallSourceSdk {
                    game: protocol::GameId::Totk,
                    setup,
                    approved: false,
                })
                .err()
                .context("Unapproved SDK setup was accepted")?;
            assert!(error.to_string().contains("Approve the SDK installation"));
        }
        assert!(!harness.left.root.join("build-logs").try_exists()?);
        harness.left.source.preferences.set(
            protocol::GameId::Dusklight,
            source_build::Preference {
                method: source_build::Method::Source,
                ..source_build::Preference::default()
            },
        )?;
        harness.left.source.plan = Some(source_build::Plan {
            game: protocol::GameId::Dusklight,
            oot_project: source_build::OotProject::Triforce,
            tag: "v2.0.3".into(),
            commit: "a".repeat(40),
            review_url: format!(
                "https://github.com/TwilitRealm/dusklight/commit/{}",
                "a".repeat(40)
            ),
        });
        assert!(
            harness
                .left
                .command(Command::BuildSource {
                    game: protocol::GameId::Dusklight,
                    commit: "a".repeat(40),
                    preference: harness
                        .left
                        .source
                        .preferences
                        .get(protocol::GameId::Dusklight)
                        .clone(),
                    approved: false,
                })
                .is_err()
        );
        harness.left.settings.play_lock = Some(PlayLock {
            owner: harness.left.identity.public.clone(),
            token: "b".repeat(64),
        });
        assert!(
            harness
                .left
                .command(Command::BuildSource {
                    game: protocol::GameId::Dusklight,
                    commit: "a".repeat(40),
                    preference: harness
                        .left
                        .source
                        .preferences
                        .get(protocol::GameId::Dusklight)
                        .clone(),
                    approved: true,
                })
                .is_err()
        );
        assert!(!harness.left.source.busy && !harness.left.install_busy);
        assert!(harness.left.settings.play_lock.is_some());
        assert_eq!(harness.left.current_hash()?, before);
        assert!(!harness.left.root.join("build-tools").try_exists()?);
        assert!(!harness.left.root.join("source-builds").try_exists()?);
        Ok(())
    }

    #[test]
    fn managed_game_relocation_is_deferred_during_builds_reservations_and_transfers() -> Result<()>
    {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let engine = &mut harness.left;
        engine.maintenance = false;
        let directory = engine.root.join("unmanaged-fixture");
        engine.settings.game_exe = Some(directory.join("dusklight.exe"));
        engine.source.busy = true;
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.source.busy = false;
        engine.game_running = true;
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.game_running = false;
        engine.settings.play_lock = Some(PlayLock {
            owner: engine.identity.public.clone(),
            token: "a".repeat(64),
        });
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.settings.play_lock = None;
        engine.iso_preparing = true;
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.iso_preparing = false;
        engine.totk.status.remote_lock = Some(PlayLock {
            owner: engine.identity.public.clone(),
            token: "a".repeat(64),
        });
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.totk.status.remote_lock = None;
        engine.source.preferences_valid = false;
        engine.try_game_layout()?;
        assert!(!engine.layout_checked.contains(&directory));
        engine.source.preferences_valid = true;
        engine.try_game_layout()?;
        assert!(engine.layout_checked.contains(&directory));
        assert!(!game_layout::pending(&engine.root)?);
        Ok(())
    }

    #[test]
    fn game_layout_recovery_blocks_commands_and_incoming_frames_until_complete() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        harness.left.layout_recovery = true;
        let before = harness.left.current_hash()?;
        assert!(
            harness
                .left
                .input(Input::Command(Command::Native {
                    game: protocol::GameId::Triforce,
                    command: NativeCommand::Refresh,
                }))
                .is_err()
        );
        assert!(
            harness
                .left
                .input(Input::Frame {
                    id: 1,
                    event: Event::Ping
                })
                .is_err()
        );
        assert_eq!(harness.left.current_hash()?, before);
        harness.left.publish();
        let snapshot = harness
            .left
            .view
            .lock()
            .map_err(|_| anyhow::anyhow!("Snapshot lock poisoned"))?
            .clone();
        assert!(snapshot.layout_recovery);
        harness.left.install_busy = true;
        harness.left.input(Input::Command(Command::Shutdown))?;
        assert!(
            harness.left.shutdown,
            "A durable layout recovery must not trap the user in the app"
        );
        Ok(())
    }

    #[test]
    fn source_build_rejects_settings_changed_after_approval_for_every_game() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let before = harness.left.current_hash()?;
        harness.left.settings.play_lock = Some(PlayLock {
            owner: harness.left.identity.public.clone(),
            token: "b".repeat(64),
        });
        for game in [
            protocol::GameId::Dusklight,
            protocol::GameId::Totk,
            protocol::GameId::Triforce,
        ] {
            let approved = source_build::Preference {
                method: source_build::Method::Source,
                jobs: 2,
                ..source_build::Preference::default()
            };
            let mut changed = approved.clone();
            changed.jobs = 3;
            harness.left.source.preferences.set(game, changed)?;
            harness.left.source.plan = Some(source_build::Plan {
                game,
                oot_project: source_build::OotProject::Triforce,
                tag: "v1.0.0-test".into(),
                commit: "a".repeat(40),
                review_url: source_build::source_url(game),
            });
            let error = harness
                .left
                .command(Command::BuildSource {
                    game,
                    commit: "a".repeat(40),
                    preference: approved,
                    approved: true,
                })
                .err()
                .context("A stale build approval was accepted")?;
            assert!(error.to_string().contains("Build preferences changed"));
        }
        assert!(!harness.left.source.busy && !harness.left.install_busy);
        assert!(!harness.left.root.join("build-logs").try_exists()?);
        assert_eq!(harness.left.current_hash()?, before);
        Ok(())
    }

    #[test]
    fn failed_and_cancelled_source_builds_leave_game_state_and_saves_unchanged() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let before = harness.left.current_hash()?;
        let settings = fs::read(harness.left.root.join("settings.json"))?;
        for cancelled in [false, true] {
            harness.left.source.completion =
                Some(source_build::Completion::Ready(protocol::GameId::Triforce));
            harness
                .left
                .begin_source_operation(protocol::GameId::Triforce, true)?;
            assert!(harness.left.source.completion.is_none());
            let error = if cancelled {
                anyhow::Error::new(source_build::Cancelled)
            } else {
                anyhow::anyhow!("Synthetic compiler failure")
            };
            let result = harness.left.input(Input::SourceBuilt {
                game: protocol::GameId::Triforce,
                result: Err(error),
            });
            assert_eq!(result.is_ok(), cancelled);
            assert!(
                !harness.left.source.busy
                    && !harness.left.source.building
                    && !harness.left.install_busy
            );
            assert!(!harness.left.totk.status.updating && !harness.left.triforce.status.updating);
            assert!(harness.left.source.built.is_none());
            assert!(harness.left.source.completion.is_none());
            assert_eq!(harness.left.current_hash()?, before);
            assert_eq!(fs::read(harness.left.root.join("settings.json"))?, settings);
        }
        Ok(())
    }

    #[test]
    fn desktop_shortcut_results_release_the_busy_guard_on_success_and_failure() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        harness.left.desktop_shortcut_busy = true;
        assert!(
            harness
                .left
                .command(Command::CreateDesktopShortcut)
                .is_err()
        );
        assert!(
            harness
                .left
                .input(Input::DesktopShortcutCreated(Err(anyhow::anyhow!(
                    "Synthetic shortcut conflict"
                ))))
                .is_err()
        );
        assert!(!harness.left.desktop_shortcut_busy);
        harness.left.desktop_shortcut_busy = true;
        harness.left.input(Input::DesktopShortcutCreated(Ok(harness
            .left
            .root
            .join("Twilight Sync.lnk"))))?;
        assert!(!harness.left.desktop_shortcut_busy);
        assert!(harness.left.message.contains("desktop shortcut is ready"));
        Ok(())
    }

    #[test]
    fn a_completed_build_with_blocked_activation_is_not_reported_ready() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        let before = harness.left.current_hash()?;
        let game = protocol::GameId::Triforce;
        harness.left.begin_source_operation(game, true)?;
        harness.left.settings.play_lock = Some(crate::config::PlayLock {
            owner: harness.left.identity.public.clone(),
            token: "a".repeat(64),
        });
        let built = source_build::Built {
            game,
            executable: harness.left.root.join("staged-game.exe"),
            directory: harness.left.root.join("staged-game"),
            tag: "v1.0.0-test".into(),
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            source: None,
            log: harness.left.root.join("build.log"),
            expected_save: None,
        };
        let result = harness.left.input(Input::SourceBuilt {
            game,
            result: Ok(built),
        });
        assert!(result.is_err());
        assert_eq!(
            harness.left.source.completion,
            Some(source_build::Completion::NeedsActivation(game))
        );
        assert!(harness.left.source.built.is_some());
        assert!(
            harness
                .left
                .source
                .error
                .as_deref()
                .is_some_and(|error| error.contains("activation needs attention"))
        );
        assert!(
            harness
                .left
                .command(Command::ActivateSourceBuild(game))
                .is_err()
        );
        assert_eq!(
            harness.left.source.completion,
            Some(source_build::Completion::NeedsActivation(game))
        );
        assert_eq!(harness.left.current_hash()?, before);
        Ok(())
    }

    #[test]
    fn retired_triforce_commands_cannot_launch_locate_build_or_activate_the_legacy_install()
    -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        let game = protocol::GameId::Triforce;
        let previous = h.left.root.join("legacy-oot");
        let staged = h.left.root.join("staged-legacy-oot");
        for (directory, progress) in [(&previous, 3), (&staged, 7)] {
            crate::triforce::tests::seed(&directory.join("user"), progress)?;
            fs::write(directory.join("Triforce.exe"), b"synthetic compiled game")?;
            fs::write(directory.join("image.bin"), b"synthetic game data")?;
            fs::create_dir(directory.join("romfs"))?;
        }
        h.left.triforce = totk::Channel::for_game(
            h.left.root.join("triforce-transfers"),
            Ok(previous.clone()),
            crate::native::Game::Triforce,
        );
        h.left.triforce.refresh()?;
        let before = crate::triforce::snapshot(&previous.join("user"))?.map(|save| save.hash);
        let staged_hash = crate::triforce::snapshot(&staged.join("user"))?.map(|save| save.hash);
        let built = source_build::Built {
            game,
            executable: staged.join("Triforce.exe"),
            directory: staged.clone(),
            tag: "v0.4.0".into(),
            commit: "a".repeat(40),
            sha256: files::sha256(b"synthetic compiled game"),
            source: None,
            log: h.left.root.join("legacy.log"),
            expected_save: staged_hash.clone(),
        };
        for project in [
            source_build::OotProject::Triforce,
            source_build::OotProject::Longshot,
        ] {
            h.left.source.preferences.triforce.oot_project = project;
            for command in [
                NativeCommand::Launch { local_only: true },
                NativeCommand::Continue {
                    expected: before.clone(),
                },
                NativeCommand::SetExecutable(previous.join("Triforce.exe")),
            ] {
                let error = h
                    .left
                    .native_command(game, command)
                    .err()
                    .context("A retired Triforce command was accepted")?;
                assert!(error.to_string().contains("no longer"));
            }
            let error = h
                .left
                .activate_source(&built)
                .err()
                .context("A retired Triforce build was activated")?;
            assert!(error.to_string().contains("no longer a supported"));
        }
        h.left.source.preferences.triforce.oot_project = source_build::OotProject::Triforce;
        for building in [false, true] {
            let error = h
                .left
                .begin_source_operation(game, building)
                .err()
                .context("A retired Triforce source operation was started")?;
            assert!(error.to_string().contains("no longer a supported"));
            assert!(!h.left.source.busy && !h.left.install_busy);
        }
        assert_eq!(h.left.triforce.executable()?, previous.join("Triforce.exe"));
        assert_eq!(
            crate::triforce::snapshot(&previous.join("user"))?.map(|save| save.hash),
            before
        );
        assert_eq!(
            crate::triforce::snapshot(&staged.join("user"))?.map(|save| save.hash),
            staged_hash
        );
        Ok(())
    }

    #[test]
    fn paired_play_defers_source_activation_and_preserves_latest_progress() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        let game = protocol::GameId::Triforce;
        let previous = h.left.root.join("previous-oot");
        let next = h.left.root.join("next-oot");
        for directory in [&previous, &next] {
            crate::triforce::tests::seed(&directory.join("user"), 3)?;
            fs::write(directory.join("longshot.exe"), b"synthetic compiled game")?;
            fs::write(directory.join("image.bin"), b"synthetic game data")?;
            fs::create_dir(directory.join("romfs"))?;
        }
        h.left.triforce = totk::Channel::for_game(
            h.left.root.join("triforce-transfers"),
            Ok(previous.clone()),
            crate::native::Game::Triforce,
        );
        h.left.triforce.refresh()?;
        let expected = crate::triforce::snapshot(&previous.join("user"))?.map(|save| save.hash);
        let before = h.left.current_hash()?;
        h.left.begin_source_operation(game, true)?;
        h.left.remote = Some(RemoteState {
            hash: before.clone(),
            save_ready: true,
            game: true,
            lock: None,
        });
        h.left.input(Input::SourceBuilt {
            game,
            result: Ok(source_build::Built {
                game,
                executable: next.join("longshot.exe"),
                directory: next.clone(),
                tag: "v0.5.0".into(),
                commit: "a".repeat(40),
                sha256: files::sha256(b"synthetic compiled game"),
                source: None,
                log: h.left.root.join("build.log"),
                expected_save: expected.clone(),
            }),
        })?;
        assert_eq!(
            h.left.source.completion,
            Some(source_build::Completion::NeedsActivation(game))
        );
        assert!(h.left.source.error.is_none());
        assert_eq!(h.left.triforce.executable()?, previous.join("longshot.exe"));
        assert!(h.left.command(Command::ActivateSourceBuild(game)).is_err());
        assert_eq!(
            crate::triforce::snapshot(&next.join("user"))?.map(|save| save.hash),
            expected
        );

        h.left.remote = None;
        crate::triforce::tests::seed(&previous.join("user"), 4)?;
        let latest = crate::triforce::snapshot(&previous.join("user"))?.map(|save| save.hash);
        h.left.command(Command::ActivateSourceBuild(game))?;
        assert_eq!(
            h.left.source.completion,
            Some(source_build::Completion::Ready(game))
        );
        assert_eq!(h.left.triforce.executable()?, next.join("longshot.exe"));
        assert_eq!(
            crate::triforce::snapshot(&next.join("user"))?.map(|save| save.hash),
            latest
        );
        assert_eq!(
            crate::triforce::snapshot(&previous.join("user"))?.map(|save| save.hash),
            latest
        );
        assert_eq!(h.left.current_hash()?, before);
        Ok(())
    }

    #[test]
    fn source_builds_advertise_idle_games_and_allow_the_paired_pc_to_reserve_play() -> Result<()> {
        for building in [
            protocol::GameId::Dusklight,
            protocol::GameId::Totk,
            protocol::GameId::Triforce,
        ] {
            let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
            h.pair()?;
            for (folder, executable, profile) in [
                ("TotKRecomp", "totk.exe", "profile"),
                ("Triforce", "Triforce.exe", "user"),
            ] {
                let directory = h.left.root.join(folder);
                fs::create_dir_all(directory.join(profile))?;
                fs::write(
                    directory.join(executable),
                    b"synthetic game, never executed",
                )?;
                if folder == "Triforce" {
                    fs::write(directory.join("image.bin"), b"synthetic marker")?;
                    fs::create_dir(directory.join("romfs"))?;
                } else {
                    fs::write(
                        directory.join(profile).join("account.uid"),
                        1_u128.to_le_bytes(),
                    )?;
                }
            }
            let before = h.left.current_hash()?;
            h.left.begin_source_operation(building, true)?;
            h.right.remote = None;
            h.left.send_state()?;
            h.pump_until(|h| h.right.remote.is_some())?;
            let remote = h
                .right
                .remote
                .as_ref()
                .context("Missing building PC state")?;
            assert!(!remote.game && remote.save_ready);
            assert_eq!(remote.hash, before);
            assert!(!h.left.totk.status.updating && !h.left.triforce.status.updating);
            for game in [protocol::GameId::Totk, protocol::GameId::Triforce] {
                let peer = h.right.identity.public.clone();
                let channel = h.left.native_channel(game)?;
                channel.bind_peer(&peer)?;
                let frames = channel.handle(Event::LeaseRequest {
                    token: token(),
                    hash: channel.status.local_hash.clone(),
                })?;
                assert!(
                    frames
                        .iter()
                        .any(|frame| matches!(frame, Event::LeaseGranted { .. })),
                    "{game:?} denied paired play during a {building:?} build"
                );
                assert!(matches!(
                    channel.shared_state(),
                    Event::State {
                        game: false,
                        save_ready: true,
                        lock: Some(_),
                        ..
                    }
                ));
                assert!(channel.require_update_idle().is_err());
            }
            let token = token();
            h.left.event(Event::LeaseRequest {
                token: token.clone(),
                hash: before.clone(),
            })?;
            assert!(play::matches(
                h.left.settings.play_lock.as_ref(),
                &h.right.identity.public,
                &token
            ));
            assert_eq!(h.left.current_hash()?, before);
            h.left.install_busy = false;
            h.left.source.busy = false;
            h.left.source.building = false;
            assert!(
                h.left.require_source_idle().is_err(),
                "Activation ignored the paired play reservation"
            );
            h.left.remote = Some(RemoteState {
                hash: before.clone(),
                save_ready: true,
                game: true,
                lock: h.left.settings.play_lock.clone(),
            });
            h.left.totk.status.remote_running = true;
            h.left.triforce.status.remote_running = true;
            h.left.begin_source_operation(building, true)?;
            assert!(play::matches(
                h.left.settings.play_lock.as_ref(),
                &h.right.identity.public,
                &token,
            ));
            assert!(h.left.totk.status.lock.is_some());
            assert!(h.left.triforce.status.lock.is_some());
            assert_eq!(h.left.current_hash()?, before);
        }
        Ok(())
    }

    #[test]
    fn a_real_game_still_denies_paired_play_while_a_source_build_is_active() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
        h.pair()?;
        h.left
            .begin_source_operation(protocol::GameId::Triforce, true)?;
        h.left.process = ProcessMonitor::for_test(true);
        h.left.event(Event::LeaseRequest {
            token: token(),
            hash: h.left.local_hash.clone(),
        })?;
        assert!(h.left.settings.play_lock.is_none());
        assert!(h.left.game_running);
        assert!(h.left.source.building);
        Ok(())
    }

    #[test]
    fn app_update_is_not_blocked_by_play_on_the_paired_pc() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        h.left.remote = Some(RemoteState {
            hash: None,
            save_ready: false,
            game: true,
            lock: None,
        });
        h.left.totk.status.remote_running = true;
        h.left.triforce.status.remote_running = true;
        h.left.require_self_update_idle()?;
        assert!(h.left.totk.require_app_update_idle().is_err());
        assert!(h.left.triforce.require_app_update_idle().is_err());
        Ok(())
    }

    #[test]
    fn opening_the_dashboard_allows_a_check_before_the_periodic_interval() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        h.left.maintenance = false;
        h.left.self_updates.enabled = true;
        assert!(
            h.left
                .should_check_for_app_update(self_update::CHECK_INTERVAL)
        );
        h.left.last_self_update_check = Some(Instant::now());
        assert!(
            !h.left
                .should_check_for_app_update(self_update::CHECK_COOLDOWN)
        );
        h.left.last_self_update_check = Instant::now().checked_sub(Duration::from_secs(60));
        assert!(
            h.left
                .should_check_for_app_update(self_update::CHECK_COOLDOWN)
        );
        assert!(
            !h.left
                .should_check_for_app_update(self_update::CHECK_INTERVAL)
        );
        h.left.self_updates.enabled = false;
        assert!(
            !h.left
                .should_check_for_app_update(self_update::CHECK_COOLDOWN)
        );
        Ok(())
    }

    #[test]
    fn app_updates_require_verified_availability_and_an_idle_manager() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        h.left.self_updates.preparing = true;
        assert!(h.left.require_idle().is_err());
        h.left.self_updates.preparing = false;
        h.left.process = ProcessMonitor::for_test(true);
        assert!(h.left.command(Command::UpdateSelf).is_err());
        h.left.process = ProcessMonitor::for_test(false);
        assert!(h.left.command(Command::UpdateSelf).is_err());
        assert!(!h.left.self_updates.preparing);
        h.left.totk.status.busy = true;
        let error = h
            .left
            .require_self_update_idle()
            .err()
            .context("Updater accepted an active TotK transfer")?;
        assert!(format!("{error:#}").contains("TotK"));
        h.left.totk.status.busy = false;
        assert!(h.left.require_self_update_idle().is_ok());
        assert!(
            !h.left.root.join("updates").try_exists()?,
            "No available release means no download or staging"
        );
        Ok(())
    }

    #[test]
    fn app_update_guard_does_not_clear_or_block_a_durable_dusklight_reservation() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        harness.left.settings.play_lock = Some(PlayLock {
            owner: harness.left.identity.public.clone(),
            token: "a".repeat(64),
        });
        harness.left.settings.persist(&harness.left.root)?;
        let before = fs::read(harness.left.root.join("settings.json"))?;
        assert!(harness.left.require_self_update_idle().is_ok());
        assert!(harness.left.require_idle().is_err());
        assert_eq!(fs::read(harness.left.root.join("settings.json"))?, before);
        assert!(harness.left.settings.play_lock.is_some());
        harness.left.process = ProcessMonitor::for_test(true);
        assert!(harness.left.require_self_update_idle().is_err());
        Ok(())
    }

    #[test]
    fn valid_stable_autosaves_are_snapshotted_while_the_game_runs() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        h.left.game_running = true;
        h.left.snapshot_tick()?;
        let candidate = h
            .left
            .history_candidate
            .as_mut()
            .context("Missing history candidate")?;
        candidate.1 = Instant::now() - Duration::from_secs(2);
        h.left.snapshot_tick()?;
        assert_eq!(h.left.history_page.stats.commits, 1);
        let path = h.left.settings.save_file.clone().context("Missing path")?;
        files::atomic_write(&path, &variant(1))?;
        h.left.snapshot_tick()?;
        h.left
            .history_candidate
            .as_mut()
            .context("Missing candidate")?
            .1 = Instant::now() - Duration::from_secs(2);
        h.left.snapshot_tick()?;
        assert_eq!(h.left.history_page.stats.commits, 2);
        assert_eq!(
            h.left.history_page.entries[0].hash,
            files::sha256(&variant(1))
        );
        assert!(
            h.left.sent_save.is_none(),
            "In-game snapshots must not send saves"
        );
        Ok(())
    }

    #[test]
    fn history_preview_commands_are_read_only_game_scoped_and_fail_closed() -> Result<()> {
        let mut harness = Harness::new(Some(variant(1)), None)?;
        harness.left.ensure_history()?;
        harness.left.totk = totk::Channel::new(
            harness.left.root.join("preview-only-totk"),
            Err(anyhow::anyhow!("No synthetic TotK installation")),
        );
        let path = harness
            .left
            .settings
            .save_file
            .clone()
            .context("Missing synthetic save")?;
        let retained = harness
            .left
            .history
            .as_mut()
            .context("Missing history")?
            .capture(&variant(1), &path, history::Reason::Observed, None)?;
        files::atomic_write(&path, &variant(2))?;
        harness.left.command(Command::RefreshSave)?;
        assert_eq!(harness.left.local_hash, Some(files::sha256(&variant(2))));
        let settings = serde_json::to_value(&harness.left.settings)?;
        harness.left.command(Command::PreviewHistory {
            game: protocol::GameId::Dusklight,
            id: retained.id.clone(),
        })?;
        let preview = harness
            .left
            .history_preview
            .as_ref()
            .context("Missing reconstructed preview")?;
        assert_eq!(preview.game, protocol::GameId::Dusklight);
        assert_eq!(preview.id, retained.id);
        assert!(matches!(preview.data, HistoryPreviewData::Dusklight(_)));
        assert_eq!(files::read_save(&path)?, variant(2));
        assert_eq!(serde_json::to_value(&harness.left.settings)?, settings);
        assert!(
            harness
                .left
                .command(Command::PreviewHistory {
                    game: protocol::GameId::Totk,
                    id: retained.id.clone()
                })
                .is_err()
        );
        assert!(
            harness.left.history_preview.is_none(),
            "Wrong-game preview must not retain old details"
        );
        assert_eq!(files::read_save(&path)?, variant(2));
        harness.left.command(Command::PreviewHistory {
            game: protocol::GameId::Dusklight,
            id: retained.id.clone(),
        })?;
        harness.left.command(Command::ClearHistoryPreview)?;
        assert!(harness.left.history_preview.is_none());
        assert!(
            harness
                .left
                .command(Command::PreviewHistory {
                    game: protocol::GameId::Dusklight,
                    id: "missing-entry".into()
                })
                .is_err()
        );
        assert!(harness.left.history_preview.is_none());
        assert_eq!(files::read_save(&path)?, variant(2));
        Ok(())
    }

    #[test]
    fn restoring_from_the_dashboard_creates_a_new_history_commit() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(1)))?;
        h.pair()?;
        h.left.ensure_history()?;
        let path = h.left.settings.save_file.clone().context("Missing path")?;
        let captured = h
            .left
            .history
            .as_mut()
            .context("Missing history")?
            .capture(&variant(1), &path, history::Reason::Observed, None)?;
        files::atomic_write(&path, &variant(2))?;
        h.left.refresh_save()?;
        h.left.command(Command::RestoreSnapshot {
            id: captured.id,
            expected: Some(files::sha256(&variant(2))),
        })?;
        assert_eq!(files::read_save(&path)?, variant(1));
        assert_eq!(
            h.left.history_page.entries[0].reason,
            history::Reason::Restored
        );
        assert!(
            h.left
                .history_page
                .entries
                .iter()
                .any(|entry| entry.hash == files::sha256(&variant(2)))
        );
        Ok(())
    }

    #[test]
    fn texture_operations_and_restore_are_blocked_during_gameplay_or_management() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        h.left.process = ProcessMonitor::for_test(true);
        assert!(
            h.left
                .command(Command::ActivateTextures {
                    id: Some("a".repeat(64)),
                    preserve_unmanaged: false
                })
                .is_err()
        );
        assert!(
            h.left
                .command(Command::RestoreSnapshot {
                    id: "b".repeat(64),
                    expected: h.left.local_hash.clone()
                })
                .is_err()
        );
        h.left.game_running = false;
        h.left.texture_busy = true;
        assert!(h.left.require_idle().is_err());
        Ok(())
    }

    #[test]
    fn consent_is_required_on_both_devices_and_persists_identity() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        assert!(!h.left.ready() && !h.right.ready());
        h.pair()?;
        assert_eq!(
            Settings::load(&h.left.root)?
                .peer
                .context("Missing peer")?
                .public_key,
            h.right.identity.public
        );
        assert_eq!(
            Settings::load(&h.right.root)?
                .peer
                .context("Missing peer")?
                .public_key,
            h.left.identity.public
        );
        assert_eq!(Identity::load(&h.left.root)?.public, h.left.identity.public);
        Ok(())
    }

    #[test]
    fn unpaired_channel_cannot_send_save_data() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let bytes = variant(0);
        assert!(
            h.right
                .event(Event::Save {
                    hash: files::sha256(&bytes),
                    base: None,
                    expected: None,
                    manual: false,
                    lease: None,
                    bytes,
                })
                .is_err()
        );
        assert!(
            !h.right
                .settings
                .save_file
                .as_ref()
                .context("No test path")?
                .try_exists()?
        );
        Ok(())
    }

    #[test]
    fn encrypted_sync_commits_only_to_the_detected_local_default() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), None)?;
        h.pair()?;
        h.left.offer_save(false)?;
        h.pump_until(|h| h.left.sent_save.is_none() && h.right.local_hash == h.left.local_hash)?;
        assert_eq!(
            files::read_save(
                h.right
                    .settings
                    .save_file
                    .as_ref()
                    .context("No test path")?
            )?,
            variant(1)
        );
        assert_eq!(h.left.settings.sync_base, h.right.settings.sync_base);
        Ok(())
    }

    #[test]
    fn conflict_requires_receiver_consent_and_preserves_the_old_copy() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(2)))?;
        let base = files::sha256(&variant(0));
        h.left.store(|s| s.sync_base = Some(base.clone()))?;
        h.right.store(|s| s.sync_base = Some(base))?;
        h.pair()?;
        assert!(h.left.offer_save(false).is_err());
        h.left.offer_save(true)?;
        h.pump_until(|h| h.right.pending_save.is_some())?;
        let path = h.right.settings.save_file.clone().context("No test path")?;
        assert_eq!(files::read_save(&path)?, variant(2));
        h.right.command(Command::AcceptSave(true))?;
        h.pump_until(|h| h.left.sent_save.is_none())?;
        assert_eq!(files::read_save(&path)?, variant(1));
        let history = h
            .right
            .history
            .as_ref()
            .context("Missing receiver history")?;
        let page = history.page(None)?;
        let old = page
            .entries
            .iter()
            .find(|entry| entry.hash == files::sha256(&variant(2)))
            .context("Replaced save was not snapshotted")?;
        assert_eq!(history.read(&old.id)?, variant(2));
        assert!(!h.right.root.join("backups").try_exists()?);
        Ok(())
    }

    #[test]
    fn declining_a_conflict_never_changes_the_destination() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(2)))?;
        h.pair()?;
        h.left.offer_save(true)?;
        h.pump_until(|h| h.right.pending_save.is_some())?;
        h.right.command(Command::AcceptSave(false))?;
        h.pump_until(|h| h.left.sent_save.is_none())?;
        assert_eq!(
            files::read_save(h.right.settings.save_file.as_ref().context("No path")?)?,
            variant(2)
        );
        Ok(())
    }

    #[test]
    fn detects_a_game_started_after_the_offer_before_commit() -> Result<()> {
        let mut h = Harness::new(Some(variant(1)), Some(variant(0)))?;
        h.pair()?;
        h.right.process = ProcessMonitor::for_test(true);
        let pending = PendingSave {
            hash: files::sha256(&variant(1)),
            expected: h.right.local_hash.clone(),
            bytes: variant(1),
            lease: None,
            deadline: Instant::now() + Duration::from_secs(120),
        };
        assert!(h.right.receive_save(pending, false).is_err());
        assert_eq!(
            files::read_save(h.right.settings.save_file.as_ref().context("No path")?)?,
            variant(0)
        );
        Ok(())
    }

    #[test]
    fn actual_elapsed_stability_is_required_not_repeated_polling() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let path = h.left.settings.save_file.clone().context("No path")?;
        files::atomic_write(&path, &variant(1))?;
        for _ in 0..20 {
            h.left.refresh_save()?;
            if h.left.stable_since.elapsed() < Duration::from_secs(2) {
                assert_eq!(h.left.stable, 0);
            }
        }
        h.left.stable_since = Instant::now() - Duration::from_secs(2);
        h.left.refresh_save()?;
        assert_eq!(h.left.stable, 2);
        Ok(())
    }

    #[test]
    fn idle_wait_preserves_poll_and_network_deadlines_and_active_cadence() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        assert_eq!(h.left.wait_timeout(), Duration::from_millis(50));
        h.left.disconnect("Testing offline idle cadence");
        h.left.pairing_until = None;
        h.left.last_process = Instant::now();
        h.left.last_network = Instant::now();
        h.left.last_verified = Instant::now();
        assert!(h.left.wait_timeout() > Duration::from_millis(900));
        assert!(h.left.wait_timeout() <= Duration::from_secs(1));
        h.left.source.busy = true;
        assert_eq!(h.left.wait_timeout(), Duration::from_millis(50));
        h.left.source.busy = false;
        h.left.last_network = Instant::now() - Duration::from_secs(5);
        assert_eq!(h.left.wait_timeout(), Duration::ZERO);
        h.left.network_job = true;
        assert!(
            h.left.wait_timeout() > Duration::ZERO,
            "An in-flight probe must not cause a busy loop"
        );
        h.left.last_verified = Instant::now() - Duration::from_secs(12);
        assert_eq!(h.left.wait_timeout(), Duration::ZERO);
        Ok(())
    }

    #[test]
    fn crash_lock_survives_disconnect_and_needs_bilateral_recovery() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        let lock = PlayLock {
            owner: h.left.identity.public.clone(),
            token: token(),
        };
        h.left.store(|s| s.play_lock = Some(lock.clone()))?;
        h.right.store(|s| s.play_lock = Some(lock))?;
        h.left.launch_pending = Some(token());
        h.left.disconnect("Simulated process/network crash");
        h.right.disconnect("Simulated process/network crash");
        assert!(h.left.launch_pending.is_none());
        assert!(Settings::load(&h.left.root)?.play_lock.is_some());
        assert!(Settings::load(&h.right.root)?.play_lock.is_some());
        h.attach()?;
        h.pump_until(|h| {
            h.left.ready() && h.right.ready() && h.left.remote.is_some() && h.right.remote.is_some()
        })?;
        h.left.command(Command::Recover)?;
        h.pump_until(|h| h.right.pending_recovery.is_some())?;
        assert!(h.left.settings.play_lock.is_some() && h.right.settings.play_lock.is_some());
        h.right.command(Command::AcceptRecovery(true))?;
        h.pump_until(|h| {
            h.left.settings.play_lock.is_none() && h.right.settings.play_lock.is_none()
        })?;
        assert!(Settings::load(&h.left.root)?.play_lock.is_none());
        assert!(Settings::load(&h.right.root)?.play_lock.is_none());
        Ok(())
    }

    #[test]
    fn a_second_owner_or_wrong_final_save_cannot_release_a_lock() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        let held = PlayLock {
            owner: h.left.identity.public.clone(),
            token: token(),
        };
        h.right.store(|s| s.play_lock = Some(held.clone()))?;
        assert!(
            h.right
                .event(Event::LeaseRelease {
                    token: held.token.clone(),
                    hash: Some("0".repeat(64))
                })
                .is_err()
        );
        assert!(h.right.settings.play_lock.is_some());
        assert!(
            h.right
                .event(Event::LeaseRelease {
                    token: token(),
                    hash: h.right.local_hash.clone()
                })
                .is_err()
        );
        assert!(h.right.settings.play_lock.is_some());
        Ok(())
    }

    #[test]
    fn changing_routers_disconnects_without_clearing_a_play_lock() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        h.left.store(|s| {
            s.play_lock = Some(PlayLock {
                owner: "a".repeat(64),
                token: token(),
            })
        })?;
        let network = Network::from_parts(
            "192.168.10.2".parse()?,
            24,
            "192.168.10.1".parse()?,
            "02-AA-BB-CC-DD-EF",
            "Different router".into(),
        )?;
        h.left.input(Input::Network(Ok(network)))?;
        assert!(h.left.link.is_none());
        assert!(h.left.listener.is_none() && h.left.discovery.is_none());
        assert!(!h.left.trusted_network());
        assert!(h.left.settings.play_lock.is_some());
        Ok(())
    }

    #[test]
    fn stale_router_checks_stop_network_activity() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        h.left.last_verified = Instant::now() - Duration::from_secs(13);
        assert!(h.left.tick().is_err());
        assert!(h.left.network.is_none() && h.left.link.is_none());
        Ok(())
    }

    #[test]
    fn game_file_transfers_commit_only_approved_inputs_over_the_encrypted_channel() -> Result<()> {
        for kind in [
            GameFileKind::OotNup,
            GameFileKind::TotkBase,
            GameFileKind::TotkUpdate,
            GameFileKind::TotkKeys,
        ] {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.left
                .link
                .as_mut()
                .context("No sender channel")?
                .game_files = true;
            h.right
                .link
                .as_mut()
                .context("No receiver channel")?
                .game_files = true;
            h.left.command(Command::SetGameFileSharing {
                kind,
                enabled: true,
            })?;
            let bytes = game_file::tests::fixture(kind);
            let source = h.left.root.join(kind.file_name());
            fs::write(&source, &bytes)?;
            let mut preference = h.left.source.preferences.get(kind.game()).clone();
            match kind {
                GameFileKind::OotNup | GameFileKind::TotkBase => {
                    preference.game_input = Some(source.clone())
                }
                GameFileKind::TotkUpdate => preference.update = Some(source.clone()),
                GameFileKind::TotkKeys => preference.keys = Some(source.clone()),
            }
            h.left.command(Command::SetSourcePreference {
                game: kind.game(),
                preference,
            })?;
            let receiver_settings = fs::read(h.right.root.join("settings.json"))?;
            h.left.command(Command::SendGameFile(kind))?;
            h.pump_until(|h| h.left.outgoing_iso.is_none() && h.left.error.is_some())?;
            assert!(h.left.ready() && h.right.ready());
            assert!(h.left.no_transfer() && h.right.no_transfer());
            assert!(h.left.transfer.is_empty() && h.right.transfer.is_empty());
            assert!(
                h.left
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("disabled on the receiving PC"))
            );
            assert!(!game_file::Permissions::load(&h.right.root)?.allows(kind));
            assert_eq!(
                fs::read(h.right.root.join("settings.json"))?,
                receiver_settings
            );
            assert!(!h.right.root.join(kind.file_name()).exists());
            if kind == GameFileKind::TotkKeys {
                assert!(
                    h.left
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("offer prod.keys again"))
                );
            }
            h.right.command(Command::SetGameFileSharing {
                kind,
                enabled: true,
            })?;
            h.left.command(Command::SendGameFile(kind))?;
            h.pump_until(|h| h.right.iso_offer.is_some())?;
            let destination = h.right.root.join(kind.file_name());
            assert!(!destination.exists() && h.right.incoming_iso.is_none());
            h.right
                .command(Command::AcceptIso(Some(destination.clone())))?;
            h.pump_until(|h| destination.exists() && h.left.outgoing_iso.is_none())?;
            assert_eq!(fs::read(&destination)?, bytes);
            assert!(h.left.no_transfer() && h.right.no_transfer());
            assert!(h.left.transfer.is_empty() && h.right.transfer.is_empty());
            let preferences = source_build::Preferences::load(&h.right.root)?;
            let received = preferences.get(kind.game());
            assert_eq!(
                match kind {
                    GameFileKind::OotNup | GameFileKind::TotkBase => &received.game_input,
                    GameFileKind::TotkUpdate => &received.update,
                    GameFileKind::TotkKeys => &received.keys,
                },
                &Some(destination)
            );
            assert!(h.right.settings.iso_file.is_none());
            if kind == GameFileKind::TotkKeys {
                for root in [&h.left.root, &h.right.root] {
                    let log = fs::read_to_string(root.join("logs").join("audit.jsonl"))?;
                    assert!(!log.contains(&"00".repeat(16)));
                    assert!(!log.contains(&files::sha256(&bytes)));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn disabled_console_key_offers_preserve_durable_play_locks() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        h.right
            .link
            .as_mut()
            .context("No receiver channel")?
            .game_files = true;
        let lock = play::acquire(None, false, &h.right.identity.public, &token())?;
        h.right.store(|settings| settings.play_lock = Some(lock))?;
        let settings = fs::read(h.right.root.join("settings.json"))?;
        h.left.send(&Event::GameFileOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
            kind: GameFileKind::TotkKeys,
        })?;
        h.pump_until(|h| h.left.error.is_some())?;
        assert!(h.left.ready() && h.right.ready());
        assert!(h.left.no_transfer() && h.right.no_transfer());
        assert_eq!(fs::read(h.right.root.join("settings.json"))?, settings);
        Ok(())
    }

    #[test]
    fn game_file_offers_require_capability_consent_and_the_matching_destination() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        let offer = |kind| Event::GameFileOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
            kind,
        };
        assert!(h.right.event(offer(GameFileKind::OotNup)).is_err());
        h.right
            .link
            .as_mut()
            .context("No receiver channel")?
            .game_files = true;
        assert!(
            h.right
                .event(Event::GameFileOffer {
                    id: "invalid".into(),
                    hash: "a".repeat(64),
                    size: 512,
                    kind: GameFileKind::OotNup,
                })
                .is_err()
        );
        h.right.event(offer(GameFileKind::OotNup))?;
        assert!(h.right.iso_offer.is_none() && h.right.ready());
        h.right.command(Command::SetGameFileSharing {
            kind: GameFileKind::OotNup,
            enabled: true,
        })?;
        h.right.event(offer(GameFileKind::TotkKeys))?;
        assert!(h.right.iso_offer.is_none() && h.right.ready());
        h.right.event(offer(GameFileKind::OotNup))?;
        let existing = h.right.root.join("existing.nup");
        fs::write(&existing, b"preserve this")?;
        assert!(h.right.accept_iso(Some(existing.clone())).is_err());
        assert_eq!(fs::read(existing)?, b"preserve this");
        h.right.event(offer(GameFileKind::OotNup))?;
        assert!(
            h.right
                .accept_iso(Some(h.right.root.join("wrong.nsp")))
                .is_err()
        );
        assert!(h.right.incoming_iso.is_none());
        Ok(())
    }

    #[test]
    fn received_game_files_reject_corruption_and_discard_interrupted_staging() -> Result<()> {
        for corrupt in [false, true] {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.right
                .link
                .as_mut()
                .context("No receiver channel")?
                .game_files = true;
            h.right.command(Command::SetGameFileSharing {
                kind: GameFileKind::OotNup,
                enabled: true,
            })?;
            let id = token();
            let bytes = game_file::tests::fixture(GameFileKind::OotNup);
            h.right.event(Event::GameFileOffer {
                id: id.clone(),
                hash: files::sha256(&bytes),
                size: bytes.len() as u64,
                kind: GameFileKind::OotNup,
            })?;
            let destination = h.right.root.join("received.nup");
            h.right.accept_iso(Some(destination.clone()))?;
            let staging = h
                .right
                .incoming_iso
                .as_ref()
                .context("No staging")?
                .temporary
                .path()
                .to_owned();
            let mut modified = bytes.clone();
            if corrupt {
                modified[200] ^= 1;
            }
            h.right.event(Event::IsoChunk {
                id: id.clone(),
                bytes: modified,
            })?;
            if corrupt {
                assert!(h.right.finish_iso(&id).is_err());
            } else {
                h.right.disconnect("Test interrupted input transfer");
            }
            assert!(!staging.exists() && !destination.exists());
        }
        Ok(())
    }

    #[test]
    fn iso_transfer_is_a_separate_disabled_by_default_permission() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        assert!(Settings::default().startup);
        assert!(!h.right.settings.iso_enabled);
        h.right.event(Event::IsoOffer {
            id: token(),
            hash: "a".repeat(64),
            size: ISO_SIZE,
        })?;
        assert!(h.right.iso_offer.is_none() && h.right.incoming_iso.is_none());
        h.pump_until(|h| h.left.error.is_some())?;
        assert!(h.left.ready() && h.right.ready());
        assert!(!h.right.settings.iso_enabled);
        Ok(())
    }

    #[test]
    fn rvz_requires_its_own_valid_offer_consent_and_matching_destination() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        h.right.event(Event::RvzOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
        })?;
        assert!(h.right.iso_offer.is_none() && h.right.ready());
        h.right.command(Command::SetIsoEnabled(true))?;
        for size in [0, 0x147, disc::MAX_IMAGE_SIZE + 1, u64::MAX] {
            assert!(
                h.right
                    .event(Event::RvzOffer {
                        id: token(),
                        hash: "a".repeat(64),
                        size
                    })
                    .is_err()
            );
            assert!(h.right.iso_offer.is_none());
        }
        h.right.event(Event::RvzOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
        })?;
        h.right.publish();
        assert_eq!(
            h.right
                .view
                .lock()
                .map_err(|_| anyhow::anyhow!("Snapshot lock poisoned"))?
                .pending_disc_format,
            Some(DiscFormat::Rvz)
        );
        assert!(h.right.incoming_iso.is_none());
        let wrong = h.right.root.join("wrong.iso");
        assert!(h.right.accept_iso(Some(wrong.clone())).is_err());
        assert!(!wrong.exists() && h.right.incoming_iso.is_none());
        h.right.event(Event::RvzOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
        })?;
        let destination = h.right.root.join("received.RVZ");
        h.right.accept_iso(Some(destination.clone()))?;
        let staged = h
            .right
            .incoming_iso
            .as_ref()
            .context("Missing staged RVZ")?
            .temporary
            .path()
            .to_path_buf();
        assert!(staged.is_file() && !destination.exists() && !h.right.no_transfer());
        assert_eq!(
            h.right.incoming_iso.as_ref().map(|image| image.format),
            Some(DiscFormat::Rvz)
        );
        h.right.disconnect("Testing interrupted RVZ");
        assert!(!staged.exists() && !destination.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn encrypted_rvz_receiver_remains_responsive_and_independently_rejects_modified_discs()
    -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        h.left.command(Command::SetIsoEnabled(true))?;
        h.right.command(Command::SetIsoEnabled(true))?;
        let (bytes, _) = disc::tests::fixture(ISO_SIZE, true)?;
        let source = h.left.root.join("modified.rvz");
        fs::write(&source, &bytes)?;
        let verified = VerifiedDisc {
            format: disc::Format::Rvz,
            sha256: files::sha256(&bytes),
            size: bytes.len() as u64,
        };
        // A paired malicious sender can lie about validation; the receiver must verify independently.
        h.left.input(Input::IsoPrepared {
            id: h.left.link.as_ref().context("Missing source channel")?.id,
            path: source,
            result: Ok(verified.into()),
        })?;
        h.pump_until(|h| h.right.iso_offer.is_some())?;
        let destination = h.right.root.join("must-not-commit.rvz");
        h.right.accept_iso(Some(destination.clone()))?;
        h.pump_until(|h| {
            h.right.iso_verifying.is_some()
                && h.left.outgoing_iso.as_ref().is_some_and(|image| image.sent)
        })?;
        assert!(!destination.exists());
        let last_seen = h
            .right
            .link
            .as_ref()
            .context("Missing receiver channel")?
            .last_seen;
        h.left.send(&Event::Ping)?;
        h.pump_until(|h| {
            h.right
                .link
                .as_ref()
                .is_some_and(|link| link.last_seen > last_seen)
        })?;
        assert!(
            h.right.iso_verifying.is_some(),
            "Verifier finished before the responsiveness check"
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let input = h
                .right_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            if matches!(&input, Input::IsoVerified { .. }) {
                let error = h
                    .right
                    .input(input)
                    .err()
                    .context("Modified disc passed receiver verification")?;
                assert!(
                    format!("{error:#}").contains("official unmodified disc"),
                    "{error:#}"
                );
                break;
            }
            h.right.input(input)?;
        }
        h.pump_until(|h| h.left.outgoing_iso.is_none())?;
        assert!(!destination.exists() && h.right.incoming_iso.is_none());
        assert!(h.right.iso_verifying.is_none());
        Ok(())
    }

    // Inject worker results here to isolate actor commit gates; disc::tests exercises the real decoder.
    fn staged_rvz(
        engine: &mut Engine,
        name: &str,
    ) -> Result<(u64, Box<PendingDisc>, VerifiedDisc)> {
        let mut bytes = vec![0_u8; 512];
        bytes[..4].copy_from_slice(b"RVZ\x01");
        let destination = engine.root.join(name);
        let mut temporary = NamedTempFile::new_in(&engine.root)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        let verified = VerifiedDisc {
            format: disc::Format::Rvz,
            sha256: files::sha256(&bytes),
            size: bytes.len() as u64,
        };
        let pending = Box::new(PendingDisc {
            id: token(),
            hash: verified.sha256.clone(),
            size: verified.size,
            format: verified.format.into(),
            temporary: temporary.into_temp_path(),
            destination,
        });
        let channel = engine.link.as_ref().context("Missing test channel")?.id;
        engine.iso_verifying = Some(DiscVerification {
            channel,
            id: pending.id.clone(),
            deadline: Instant::now() + disc::VERIFY_TIMEOUT,
        });
        engine.transfer = "Verifying RVZ".into();
        assert!(!engine.no_transfer());
        Ok((channel, pending, verified))
    }

    #[test]
    fn verified_rvz_commits_compressed_bytes_and_never_clobbers_a_destination() -> Result<()> {
        for existing in [false, true] {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.right.command(Command::SetIsoEnabled(true))?;
            let (channel, pending, verified) = staged_rvz(&mut h.right, "received.rvz")?;
            let destination = pending.destination.clone();
            let staged = pending.temporary.to_path_buf();
            let hash = verified.sha256.clone();
            if existing {
                fs::write(&destination, b"keep my original image")?;
            }
            let result = h.right.input(Input::IsoVerified {
                channel,
                pending,
                result: Ok(verified),
            });
            assert!(!staged.exists() && h.right.iso_verifying.is_none());
            if existing {
                assert!(result.is_err());
                assert_eq!(fs::read(&destination)?, b"keep my original image");
                assert!(h.right.settings.iso_file.is_none());
            } else {
                result?;
                assert_eq!(files::sha256(&fs::read(&destination)?), hash);
                assert_eq!(h.right.settings.iso_file.as_ref(), Some(&destination));
                assert!(
                    h.right
                        .message
                        .contains("RVZ received, verified, and committed")
                );
                assert!(h.right.transfer.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn rvz_worker_failure_or_result_mismatch_discards_staging() -> Result<()> {
        for mismatch in 0..4 {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.right.command(Command::SetIsoEnabled(true))?;
            let (channel, pending, mut verified) = staged_rvz(&mut h.right, "rejected.rvz")?;
            let destination = pending.destination.clone();
            let staged = pending.temporary.to_path_buf();
            let result = match mismatch {
                0 => Err(anyhow::anyhow!("Synthetic decoder rejection")),
                1 => {
                    verified.sha256 = "f".repeat(64);
                    Ok(verified)
                }
                2 => {
                    verified.size += 1;
                    Ok(verified)
                }
                _ => {
                    verified.format = disc::Format::Iso;
                    Ok(verified)
                }
            };
            assert!(
                h.right
                    .input(Input::IsoVerified {
                        channel,
                        pending,
                        result
                    })
                    .is_err()
            );
            assert!(!staged.exists() && !destination.exists());
            assert!(h.right.iso_verifying.is_none() && h.right.transfer.is_empty());
        }
        Ok(())
    }

    #[test]
    fn rvz_commit_rechecks_game_locks_router_permission_and_management() -> Result<()> {
        for change in 0..6 {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.right.command(Command::SetIsoEnabled(true))?;
            let (channel, pending, verified) = staged_rvz(&mut h.right, "blocked.rvz")?;
            let destination = pending.destination.clone();
            let staged = pending.temporary.to_path_buf();
            match change {
                0 => h.right.process = ProcessMonitor::for_test(true),
                1 => {
                    h.right.settings.play_lock = Some(PlayLock {
                        owner: h.right.identity.public.clone(),
                        token: token(),
                    })
                }
                2 => {
                    h.right
                        .remote
                        .as_mut()
                        .context("Missing remote state")?
                        .game = true
                }
                3 => h.right.last_verified = Instant::now() - Duration::from_secs(13),
                4 => h.right.settings.iso_enabled = false,
                _ => h.right.install_busy = true,
            }
            assert!(
                h.right
                    .input(Input::IsoVerified {
                        channel,
                        pending,
                        result: Ok(verified)
                    })
                    .is_err()
            );
            assert!(!staged.exists() && !destination.exists());
            assert!(h.right.iso_verifying.is_none() && h.right.link.is_none());
        }
        Ok(())
    }

    #[test]
    fn peer_reported_error_cancels_rvz_verification_without_dropping_the_pairing() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        h.right.command(Command::SetIsoEnabled(true))?;
        h.right.event(Event::RvzOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
        })?;
        h.right.event(Event::Error {
            message: "Offer withdrawn".into(),
        })?;
        assert!(h.right.iso_offer.is_none() && h.right.ready());
        h.right.event(Event::RvzOffer {
            id: token(),
            hash: "a".repeat(64),
            size: 512,
        })?;
        let interrupted = h.right.root.join("interrupted.rvz");
        h.right.accept_iso(Some(interrupted.clone()))?;
        let partial = h
            .right
            .incoming_iso
            .as_ref()
            .context("Missing RVZ staging")?
            .temporary
            .path()
            .to_path_buf();
        h.right.event(Event::Error {
            message: "Sender stopped".into(),
        })?;
        assert!(h.right.incoming_iso.is_none() && !partial.exists() && !interrupted.exists());
        assert!(h.right.no_transfer() && h.right.ready());
        let (channel, pending, verified) = staged_rvz(&mut h.right, "cancelled-by-partner.rvz")?;
        let destination = pending.destination.clone();
        let staged = pending.temporary.to_path_buf();
        let cancelled = h.right.cancel_transfer.clone();
        h.right.event(Event::Error {
            message: "Disc transfer was cancelled".into(),
        })?;
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!h.right.cancel_transfer.load(Ordering::Acquire));
        assert!(h.right.iso_verifying.is_none() && h.right.no_transfer() && h.right.ready());
        h.right.input(Input::IsoVerified {
            channel,
            pending,
            result: Ok(verified),
        })?;
        assert!(!staged.exists() && !destination.exists());
        assert!(h.right.ready());
        Ok(())
    }

    #[test]
    fn stale_rvz_results_do_not_commit_or_clear_a_newer_job() -> Result<()> {
        for disconnected in [false, true] {
            let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
            h.pair()?;
            h.right.command(Command::SetIsoEnabled(true))?;
            let (channel, pending, verified) = staged_rvz(&mut h.right, "stale.rvz")?;
            let destination = pending.destination.clone();
            let staged = pending.temporary.to_path_buf();
            let newer_id = token();
            if disconnected {
                h.right.disconnect("Cancelling verification");
                assert!(h.right.cancel_transfer.load(Ordering::Acquire));
            } else {
                h.right
                    .iso_verifying
                    .as_mut()
                    .context("Missing verification")?
                    .id = newer_id.clone();
                h.right.transfer = "Newer verification".into();
            }
            h.right.input(Input::IsoVerified {
                channel,
                pending,
                result: Ok(verified),
            })?;
            assert!(!staged.exists() && !destination.exists());
            if disconnected {
                assert!(h.right.iso_verifying.is_none());
            } else {
                assert_eq!(
                    h.right.iso_verifying.as_ref().map(|job| &job.id),
                    Some(&newer_id)
                );
                assert_eq!(h.right.transfer, "Newer verification");
            }
        }
        Ok(())
    }

    #[test]
    fn pinned_identity_is_not_silently_replaced() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        h.pair()?;
        h.left.disconnect("Testing a changed identity");
        h.right.disconnect("Testing a changed identity");
        h.left.store(|s| {
            if let Some(peer) = &mut s.peer {
                peer.public_key = "f".repeat(64);
            }
        })?;
        assert!(h.attach().is_err());
        assert_eq!(
            h.left
                .settings
                .peer
                .as_ref()
                .context("Missing pin")?
                .public_key,
            "f".repeat(64)
        );
        assert!(h.left.link.is_none());
        Ok(())
    }

    #[test]
    fn final_save_is_committed_before_both_play_locks_are_released() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), Some(variant(0)))?;
        h.pair()?;
        let old_hash = files::sha256(&variant(0));
        let held = PlayLock {
            owner: h.left.identity.public.clone(),
            token: token(),
        };
        h.left.store(|s| {
            s.play_lock = Some(held.clone());
            s.sync_base = Some(old_hash.clone());
        })?;
        h.right.store(|s| {
            s.play_lock = Some(held.clone());
            s.sync_base = Some(old_hash);
        })?;
        h.left.managed_token = Some(held.token);
        h.left.send_state()?;
        h.right.send_state()?;
        h.pump_until(|h| {
            h.left.remote.as_ref().is_some_and(|r| r.lock.is_some())
                && h.right.remote.as_ref().is_some_and(|r| r.lock.is_some())
        })?;
        let path = h.left.settings.save_file.clone().context("Missing path")?;
        files::atomic_write(&path, &variant(1))?;
        h.left.refresh_save()?;
        h.left.stable_since = Instant::now() - Duration::from_secs(2);
        h.left.refresh_save()?;
        h.left.sync_tick()?;
        assert!(h.left.settings.play_lock.is_some() && h.right.settings.play_lock.is_some());
        h.pump_until(|h| h.left.sent_save.is_none() && h.right.local_hash == h.left.local_hash)?;
        assert!(h.left.settings.play_lock.is_some() && h.right.settings.play_lock.is_some());
        h.left.sync_tick()?;
        h.pump_until(|h| {
            h.left.settings.play_lock.is_none() && h.right.settings.play_lock.is_none()
        })?;
        assert_eq!(
            files::read_save(
                h.right
                    .settings
                    .save_file
                    .as_ref()
                    .context("Missing path")?
            )?,
            variant(1)
        );
        Ok(())
    }

    #[test]
    fn native_saves_sync_between_raw_and_gci_storage_in_both_directions() -> Result<()> {
        for (left_raw, right_raw) in [(true, false), (false, true), (true, true)] {
            let first = native_variant(1);
            let old = native_variant(0);
            let mut h = Harness::new(Some(first.clone()), Some(old.clone()))?;
            if left_raw {
                use_raw_card(&mut h.left, Some(&first))?;
            }
            let raw_path = if right_raw {
                Some(use_raw_card(&mut h.right, Some(&old))?)
            } else {
                None
            };
            h.pair()?;
            h.left.command(Command::SendSave)?;
            h.pump_until(|h| h.right.pending_save.is_some())?;
            h.right.command(Command::AcceptSave(true))?;
            let expected = files::sha256(&first);
            h.pump_until(|h| {
                h.left.sent_save.is_none() && h.right.local_hash.as_ref() == Some(&expected)
            })?;
            assert_eq!(
                files::read_save(
                    h.right
                        .settings
                        .save_file
                        .as_ref()
                        .context("Missing save")?
                )?,
                first
            );
            let previous = h
                .right
                .history
                .as_ref()
                .context("Missing history")?
                .page(None)?
                .entries
                .into_iter()
                .find(|entry| entry.hash == files::sha256(&old))
                .context("Previous save was not retained")?;
            h.right.command(Command::RestoreSnapshot {
                id: previous.id,
                expected: Some(expected),
            })?;
            assert_eq!(
                files::read_save(
                    h.right
                        .settings
                        .save_file
                        .as_ref()
                        .context("Missing save")?
                )?,
                old
            );
            if let Some(path) = raw_path {
                assert_eq!(
                    fs::metadata(path)?.len(),
                    crate::raw_card::tests::empty().len() as u64
                );
            }
        }
        Ok(())
    }

    #[test]
    fn an_empty_formatted_raw_card_receives_and_snapshots_only_the_game_save() -> Result<()> {
        let bytes = native_variant(1);
        let mut h = Harness::new(Some(bytes.clone()), None)?;
        let path = use_raw_card(&mut h.right, None)?;
        let original = fs::read(&path)?;
        assert!(h.right.save_valid && h.right.local_hash.is_none());
        h.right.snapshot_tick()?;
        h.pair()?;
        h.left.command(Command::SendSave)?;
        let expected = files::sha256(&bytes);
        h.pump_until(|h| {
            h.left.sent_save.is_none() && h.right.local_hash.as_ref() == Some(&expected)
        })?;
        assert_eq!(files::read_save(&path)?, bytes);
        assert_eq!(
            &fs::read(&path)?[..crate::raw_card::BLOCK],
            &original[..crate::raw_card::BLOCK]
        );
        let stats = h
            .right
            .history
            .as_ref()
            .context("Missing history")?
            .stats()?;
        assert_eq!(stats.logical_bytes, files::SAVE_SIZE as u64);
        assert!(stats.stored_bytes < 64 * 1024);
        Ok(())
    }

    #[test]
    fn storage_format_changes_cancel_a_pending_save_without_converting_or_touching_files()
    -> Result<()> {
        let mut h = Harness::new(Some(native_variant(1)), Some(native_variant(0)))?;
        h.pair()?;
        h.left.command(Command::SendSave)?;
        h.pump_until(|h| h.right.pending_save.is_some())?;
        let original = h
            .right
            .settings
            .save_file
            .clone()
            .context("Missing GCI path")?;
        files::atomic_write(
            &h.right.default_profile.join("config.json"),
            br#"{"backend.cardFileType":0}"#,
        )?;
        let error = h
            .right
            .command(Command::AcceptSave(true))
            .err()
            .context("Changed storage accepted the save")?;
        assert!(format!("{error:#}").contains("memory-card format changed"));
        assert_eq!(files::read_save(&original)?, native_variant(0));
        assert!(!h.right.default_profile.join("MemoryCardA.USA.raw").exists());
        Ok(())
    }

    #[test]
    fn local_texture_install_detects_and_prepares_the_profile_without_a_config_picker() -> Result<()>
    {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let executable = h.left.root.join("dusklight.exe");
        fs::write(&executable, b"not executed")?;
        h.left.command(Command::SetExecutable(executable))?;
        let wrong = h.left.root.join("not-the-game-profile");
        h.left.settings.texture_profile = Some(wrong.clone());
        let source = textures::tests::source(&h.left.root)?;
        h.left.command(Command::ImportTextures {
            source: "local-hd".into(),
            version: "test".into(),
            path: source,
            preserve_unmanaged: false,
        })?;
        h.pump_until(|h| !h.left.texture_busy)?;
        assert_eq!(
            h.left.settings.texture_profile.as_ref(),
            Some(&h.left.default_profile)
        );
        assert!(h.left.texture_state.active.is_some());
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(h.left.default_profile.join("config.json"))?)?;
        assert_eq!(
            config.get("game.enableTextureReplacements"),
            Some(&serde_json::Value::Bool(true))
        );
        assert!(!wrong.exists());
        Ok(())
    }

    #[test]
    fn old_custom_selection_is_ignored_without_opening_or_modifying_its_file() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let default = h
            .left
            .settings
            .save_file
            .clone()
            .context("Missing automatic path")?;
        let old = h.left.root.join("my-directory-experiment.gci");
        fs::write(&old, b"not a GCI; never inspect, rename, or overwrite this")?;
        let network = h.left.settings.network.clone();
        h.left.store(|settings| {
            settings.save_file = Some(old.clone());
            settings.sync_base = Some("a".repeat(64));
        })?;
        h.left.save_profile = None;
        h.left.refresh_save()?;
        assert_eq!(h.left.settings.save_file.as_ref(), Some(&default));
        assert_eq!(h.left.local_hash, Some(files::sha256(&variant(0))));
        assert!(h.left.settings.sync_base.is_none());
        assert_eq!(h.left.settings.network, network);
        assert_eq!(
            fs::read(&old)?,
            b"not a GCI; never inspect, rename, or overwrite this"
        );
        assert_eq!(fs::read(default)?, variant(0));
        assert_eq!(
            Settings::load(&h.left.root)?.save_file,
            h.left.settings.save_file
        );
        Ok(())
    }

    #[test]
    fn active_profile_changes_are_detected_without_moving_saves_or_resetting_game_settings()
    -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let old = h
            .left
            .settings
            .save_file
            .clone()
            .context("Missing automatic path")?;
        let custom = h.left.root.join("existing-dusklight-profile");
        let path = save_location::path_for_identity(&custom, &files::validate_save(&variant(1))?)?;
        save_location::prepare(&path)?;
        files::atomic_write(&path, &variant(1))?;
        let config = b"{\"backend.cardFileType\":1,\"video.enableVsync\":false}";
        fs::write(custom.join("config.json"), config)?;
        files::atomic_write(
            &h.left.default_profile.join("data_location.json"),
            &serde_json::to_vec(
                &serde_json::json!({"version":1,"mode":"custom","customPath":custom}),
            )?,
        )?;
        h.left
            .store(|settings| settings.sync_base = Some(files::sha256(&variant(0))))?;
        h.left.refresh_save()?;
        assert_eq!(h.left.settings.save_file.as_ref(), Some(&path));
        assert_eq!(h.left.local_hash, Some(files::sha256(&variant(1))));
        assert!(h.left.settings.sync_base.is_none());
        assert_eq!(fs::read(old)?, variant(0));
        assert_eq!(fs::read(&path)?, variant(1));
        assert_eq!(fs::read(custom.join("config.json"))?, config);
        Ok(())
    }

    #[test]
    fn first_received_save_selects_its_default_region_without_a_picker_or_fake_file() -> Result<()>
    {
        let bytes = save_location::tests::stock_save("GZ2P");
        let mut h = Harness::new(Some(bytes.clone()), None)?;
        let empty = h
            .right
            .settings
            .save_file
            .clone()
            .context("Missing automatic path")?;
        assert!(!empty.exists());
        assert!(!empty.parent().context("Missing Card A")?.exists());
        assert!(h.right.save_valid);
        h.pair()?;
        h.left.command(Command::SendSave)?;
        let hash = files::sha256(&bytes);
        h.pump_until(|h| h.right.local_hash.as_ref() == Some(&hash) && h.left.sent_save.is_none())?;
        let expected = h
            .right
            .default_profile
            .join("EUR")
            .join("Card A")
            .join("01-GZ2P-gczelda2.gci");
        assert_eq!(h.right.settings.save_file.as_ref(), Some(&expected));
        assert_eq!(fs::read(expected)?, bytes);
        assert!(!empty.exists());
        Ok(())
    }

    #[test]
    fn running_game_keeps_its_profile_and_detects_its_first_regional_save() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        let original = h
            .left
            .save_profile
            .clone()
            .context("Missing original profile")?;
        let lock = PlayLock {
            owner: h.left.identity.public.clone(),
            token: token(),
        };
        h.left
            .store(|settings| settings.play_lock = Some(lock.clone()))?;
        h.left.managed_token = Some(lock.token);
        h.left.game_running = true;
        let custom = h.left.root.join("next-profile");
        fs::create_dir_all(&h.left.default_profile)?;
        files::atomic_write(
            &h.left.default_profile.join("data_location.json"),
            &serde_json::to_vec(
                &serde_json::json!({"version":1,"mode":"custom","customPath":custom,"previousPath":original}),
            )?,
        )?;
        let bytes = save_location::tests::stock_save("GZ2J");
        let path = save_location::path_for_identity(&original, &files::validate_save(&bytes)?)?;
        save_location::prepare(&path)?;
        files::atomic_write(&path, &bytes)?;
        h.left.refresh_save()?;
        assert_eq!(h.left.save_profile.as_ref(), Some(&original));
        assert_eq!(h.left.settings.save_file.as_ref(), Some(&path));
        h.left.game_running = false;
        h.left.refresh_save()?;
        assert_eq!(h.left.local_hash, Some(files::sha256(&bytes)));
        assert!(h.left.settings.play_lock.is_some());
        h.left.store(|settings| settings.play_lock = None)?;
        h.left.managed_token = None;
        let error = h
            .left
            .refresh_save()
            .err()
            .context("Pending game migration was ignored")?;
        assert!(format!("{error:#}").contains("migration"));
        assert!(h.left.settings.save_file.is_none() && !h.left.save_valid);
        assert_eq!(fs::read(path)?, bytes);
        assert!(!custom.exists());
        Ok(())
    }

    #[test]
    fn snapshot_restore_to_an_empty_pc_uses_the_snapshots_default_region() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        let bytes = save_location::tests::stock_save("RZDP");
        h.right.ensure_history()?;
        let source = h.right.root.join("old-snapshot-source.gci");
        let capture = h.right.history.as_mut().context("No history")?.capture(
            &bytes,
            &source,
            history::Reason::Observed,
            None,
        )?;
        h.right.command(Command::RestoreSnapshot {
            id: capture.id,
            expected: None,
        })?;
        let path = h
            .right
            .default_profile
            .join("EUR")
            .join("Card A")
            .join("01-RZDP-gczelda2.gci");
        assert_eq!(h.right.settings.save_file.as_ref(), Some(&path));
        assert_eq!(fs::read(path)?, bytes);
        assert!(!source.exists());
        assert!(
            h.right
                .history_page
                .entries
                .iter()
                .any(|entry| entry.reason == history::Reason::Restored)
        );
        Ok(())
    }

    #[test]
    fn ambiguous_defaults_pause_sync_instead_of_reusing_an_old_manual_path() -> Result<()> {
        let mut h = Harness::new(Some(variant(0)), None)?;
        let bytes = save_location::tests::stock_save("GZ2P");
        let other = save_location::path_for_identity(
            &h.left.default_profile,
            &files::validate_save(&bytes)?,
        )?;
        save_location::prepare(&other)?;
        files::atomic_write(&other, &bytes)?;
        let old = h.left.root.join("manual-path.gci");
        fs::write(&old, b"untouched")?;
        h.left.settings.save_file = Some(old.clone());
        h.left.save_profile = None;
        let error = h
            .left
            .refresh_save()
            .err()
            .context("Ambiguous saves were accepted")?;
        assert!(format!("{error:#}").contains("Multiple"));
        h.left.report(error);
        assert!(
            h.left.error.is_some() && !h.left.save_valid && h.left.settings.save_file.is_none()
        );
        assert_eq!(fs::read(old)?, b"untouched");
        assert_eq!(fs::read(other)?, bytes);
        Ok(())
    }

    #[test]
    fn desktop_recovery_clears_only_the_reported_desktop_error() {
        let detail = format!(
            "Background desktop error: {}",
            std::io::Error::from_raw_os_error(1460)
        );
        let mut error = Some(detail.clone());
        clear_desktop_error(&mut error, &detail);
        assert!(error.is_none());

        error = Some("Unrelated network problem".into());
        clear_desktop_error(&mut error, &detail);
        assert_eq!(error.as_deref(), Some("Unrelated network problem"));

        error = Some(format!("{detail}; AUDIT FAILURE: storage unavailable"));
        clear_desktop_error(&mut error, &detail);
        assert!(error.is_some());

        error = None;
        clear_desktop_error(&mut error, &detail);
        assert!(error.is_none());
    }

    #[test]
    fn save_detection_recovers_automatically_without_dismissing_unrelated_errors() -> Result<()> {
        for unrelated in [false, true] {
            let mut h = Harness::new(Some(variant(0)), None)?;
            let bytes = save_location::tests::stock_save("GZ2P");
            let other = save_location::path_for_identity(
                &h.left.default_profile,
                &files::validate_save(&bytes)?,
            )?;
            save_location::prepare(&other)?;
            files::atomic_write(&other, &bytes)?;
            let error = h
                .left
                .refresh_save()
                .err()
                .context("Expected an ambiguous location")?;
            h.left.report(error);
            assert!(h.left.error.is_some());
            if unrelated {
                h.left.error = Some("Unrelated network problem".into());
            }
            fs::remove_file(other)?;
            h.left.refresh_save()?;
            assert!(h.left.save_valid && h.left.settings.save_file.is_some());
            assert_eq!(
                h.left.error.as_deref(),
                if unrelated {
                    Some("Unrelated network problem")
                } else {
                    None
                }
            );
        }
        Ok(())
    }

    #[test]
    fn receiving_checks_profile_changes_before_the_next_poll_and_never_writes_the_old_profile()
    -> Result<()> {
        for conflict in [false, true] {
            let mut h = Harness::new(Some(variant(1)), Some(variant(0)))?;
            h.pair()?;
            let old = h
                .right
                .settings
                .save_file
                .clone()
                .context("Missing default save")?;
            let old_hash = files::sha256(&variant(0));
            if conflict {
                h.left.command(Command::SendSave)?;
                h.pump_until(|h| h.right.pending_save.is_some())?;
            }
            let custom = h.right.root.join("new-active-profile");
            let new =
                save_location::path_for_identity(&custom, &files::validate_save(&variant(2))?)?;
            save_location::prepare(&new)?;
            files::atomic_write(&new, &variant(2))?;
            files::atomic_write(
                &h.right.default_profile.join("data_location.json"),
                &serde_json::to_vec(
                    &serde_json::json!({"version":1,"mode":"custom","customPath":custom}),
                )?,
            )?;
            let result = if conflict {
                h.right.command(Command::AcceptSave(true))
            } else {
                h.right.event(Event::Save {
                    hash: files::sha256(&variant(1)),
                    base: Some(old_hash.clone()),
                    expected: Some(old_hash),
                    manual: false,
                    lease: None,
                    bytes: variant(1),
                })
            };
            let error = result
                .err()
                .context("Changed profile accepted a stale offer")?;
            assert!(
                format!("{error:#}").contains("active profile changed"),
                "{error:#}"
            );
            assert_eq!(fs::read(old)?, variant(0));
            assert_eq!(fs::read(new)?, variant(2));
        }
        Ok(())
    }

    #[test]
    fn changed_profile_during_play_approval_is_rejected_before_launching() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        h.pair()?;
        let executable = h.left.root.join("dusklight.exe");
        fs::write(&executable, b"fixture that must never execute")?;
        h.left.command(Command::SetExecutable(executable))?;
        h.left.request_launch()?;
        let token = h
            .left
            .launch_pending
            .clone()
            .context("Missing play request")?;
        let custom = h.left.root.join("changed-profile");
        fs::create_dir_all(&h.left.default_profile)?;
        files::atomic_write(
            &h.left.default_profile.join("data_location.json"),
            &serde_json::to_vec(
                &serde_json::json!({"version":1,"mode":"custom","customPath":custom}),
            )?,
        )?;
        let error = h
            .left
            .event(Event::LeaseGranted { token })
            .err()
            .context("Changed profile was launched")?;
        assert!(
            format!("{error:#}").contains("profile changed"),
            "{error:#}"
        );
        assert!(h.left.child.is_none() && h.left.managed_token.is_none());
        assert!(h.left.settings.play_lock.is_some());
        Ok(())
    }

    #[test]
    fn first_play_can_reserve_two_explicit_empty_save_destinations() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        h.pair()?;
        assert!(h.left.save_valid && h.right.save_valid);
        assert!(h.left.local_hash.is_none() && h.right.local_hash.is_none());
        let token = token();
        h.right.event(Event::LeaseRequest {
            token: token.clone(),
            hash: None,
        })?;
        assert!(play::matches(
            h.right.settings.play_lock.as_ref(),
            &h.left.identity.public,
            &token
        ));
        assert!(Settings::load(&h.right.root)?.play_lock.is_some());
        Ok(())
    }

    #[test]
    fn source_backup_cleanup_reports_progress_and_releases_guards_on_every_outcome() -> Result<()> {
        for outcome in ["completed", "cancelled", "failed", "finalizing"] {
            let mut h = Harness::new(None, None)?;
            let directory = h.left.root.join("Games").join("Longshot");
            fs::create_dir_all(&directory)?;
            let selected = directory.join("longshot.exe");
            fs::write(&selected, b"selected program; never executed")?;
            h.left.triforce.status.executable = Some(selected.clone());
            h.left.source.preferences.triforce.oot_project = source_build::OotProject::Longshot;
            let (ready_tx, ready_rx) = bounded(0);
            let (continue_tx, continue_rx) = bounded(0);
            let checked = directory.join("old-game-data.bin");
            h.left.start_backup_cleanup(
                protocol::GameId::Triforce,
                directory.clone(),
                move |_, progress| {
                    if outcome == "finalizing" {
                        progress(game_layout::CleanupProgress {
                            path: &checked,
                            bytes: 0,
                            removing: false,
                        })?;
                    }
                    ready_tx.send(()).context("Cleanup test receiver stopped")?;
                    continue_rx
                        .recv_timeout(Duration::from_secs(5))
                        .context("Cleanup test did not resume")?;
                    progress(game_layout::CleanupProgress {
                        path: &checked,
                        bytes: 64 * 1024,
                        removing: outcome == "finalizing",
                    })?;
                    if outcome == "failed" {
                        bail!("Previous save backup could not be verified");
                    }
                    Ok("Old-file cleanup completed.".into())
                },
            )?;
            ready_rx
                .recv_timeout(Duration::from_secs(5))
                .context("Cleanup test did not start")?;
            assert!(h.left.compacting_backup && h.left.install_busy && h.left.source.busy);
            assert!(!h.left.source.building);
            assert!(h.left.source.progress.started.is_some());
            let error = h
                .left
                .input(Input::Command(Command::RefreshSave))
                .err()
                .context("Cleanup did not guard game commands")?;
            assert_eq!(error.to_string(), BACKUP_CLEANUP_WAIT);
            h.left.report(error);
            if matches!(outcome, "cancelled" | "finalizing") {
                h.left.input(Input::Command(Command::CancelSource))?;
                assert!(h.left.source_cancel.load(Ordering::Acquire));
            } else if outcome == "failed" {
                h.left.error = Some("Unrelated network error".into());
            }
            continue_tx.send(()).context("Cleanup worker stopped")?;
            while h.left.compacting_backup {
                let input = h
                    .left_rx
                    .recv_timeout(Duration::from_secs(5))
                    .context("Cleanup did not release its guards")?;
                let finished = matches!(&input, Input::SourceBackupCleaned { .. });
                let result = h.left.input(input);
                if finished && outcome == "failed" {
                    assert!(
                        result
                            .err()
                            .context("Cleanup failure was hidden")?
                            .to_string()
                            .contains("save backup")
                    );
                } else {
                    result?;
                }
            }
            assert!(!h.left.install_busy && !h.left.source.busy);
            assert_eq!(h.left.triforce.status.executable.as_ref(), Some(&selected));
            assert!(selected.is_file());
            if outcome == "finalizing" {
                assert!(
                    h.left.source.progress.report.stage.starts_with("Deleting"),
                    "The deletion phase was hidden by progress throttling"
                );
            }
            assert_eq!(
                game_layout::retained_cleanup(&h.left.root)?.contains(&directory),
                matches!(outcome, "cancelled" | "failed")
            );
            if outcome == "cancelled" {
                assert_eq!(h.left.source.message, BACKUP_CLEANUP_CANCELLED);
                assert!(h.left.source.error.is_none() && h.left.error.is_none());
            } else {
                assert!(
                    h.left
                        .source
                        .progress
                        .report
                        .activity
                        .contains("old-game-data.bin")
                );
                assert_eq!(h.left.source.error.is_some(), outcome == "failed");
                assert_eq!(
                    h.left.error.as_deref(),
                    (outcome == "failed").then_some("Unrelated network error")
                );
            }
            h.left.input(Input::Command(Command::RefreshSave))?;
        }
        Ok(())
    }

    #[test]
    fn superseded_game_folders_are_removed_once_games_are_idle() -> Result<()> {
        let mut h = Harness::new(None, None)?;
        let games = h.left.root.join("Games");
        let backup = games.join(format!(".twilight-sync-backup-{}", "c".repeat(32)));
        fs::create_dir_all(backup.join("romfs"))?;
        let dusklight = games.join("Dusklight");
        let old_version = dusklight.join("source-v2.0.3-0123456789ab-Q1w2E3");
        fs::create_dir_all(old_version.join("game"))?;
        let executable = dusklight.join("dusklight.exe");
        fs::write(&executable, b"synthetic file, never executed")?;
        h.left.settings.game_exe = Some(executable);
        h.left.test_games = Some(games);
        h.left.game_running = true;
        h.left.try_post_update()?;
        assert!(!h.left.post_updating && backup.exists() && old_version.exists());
        h.left.game_running = false;
        h.left.try_post_update()?;
        assert!(h.left.post_updating && h.left.install_busy);
        h.pump_until(|h| !h.left.post_updating)?;
        assert!(!backup.exists() && !h.left.install_busy && !h.left.post_update_due);
        assert!(!old_version.exists());
        assert!(
            h.left
                .message
                .starts_with("Removed 2 superseded game folders"),
            "{}",
            h.left.message
        );
        Ok(())
    }
}
