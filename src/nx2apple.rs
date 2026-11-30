use crate::{
    files::{ensure_safe_path, sha256},
    native,
    sync_policy::{self, Decision},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const LONGSHOT_TITLE: &str = "0400486024DEC000";
const TOTK_TITLE: &str = "0100F2C0115B6000";
const MAGIC: &[u8; 8] = b"DMSYNC1\n";
const END: &[u8; 8] = b"DMSYNCE\n";
const HEADER_SIZE: usize = 144;
const MAX_ENTRIES: usize = 10_000;
const MAX_PAYLOAD: usize = 512 * 1024 * 1024;
const MAX_CONTAINER: usize = MAX_PAYLOAD + MAX_ENTRIES * (24 + 1023 + 1024) + HEADER_SIZE + 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Game {
    #[default]
    Longshot,
    Totk,
}

impl Game {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Longshot => 0,
            Self::Totk => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Longshot => "Longshot",
            Self::Totk => "TotK Recomp",
        }
    }

    pub fn id(self) -> crate::protocol::GameId {
        self.native().id()
    }

    pub(crate) fn native(self) -> native::Game {
        match self {
            Self::Longshot => native::Game::Triforce,
            Self::Totk => native::Game::Totk,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Longshot => LONGSHOT_TITLE,
            Self::Totk => TOTK_TITLE,
        }
    }

    fn from_title(title: &str) -> Result<Self> {
        match title {
            LONGSHOT_TITLE => Ok(Self::Longshot),
            TOTK_TITLE => Ok(Self::Totk),
            _ => bail!("NX2Apple save belongs to an unsupported title"),
        }
    }

    fn backup_profile(self) -> &'static str {
        match self {
            Self::Longshot => "longshot-user",
            Self::Totk => "totk-profile",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub game: Game,
    pub enabled: bool,
    pub cloud_dir: Option<PathBuf>,
    #[serde(alias = "longshot_game")]
    pub game_dir: Option<PathBuf>,
    #[serde(alias = "longshot_user")]
    pub user_dir: Option<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub automatic_paths: bool,
    pub auto_export: bool,
    pub base: Option<String>,
}

impl Settings {
    pub fn totk() -> Self {
        Self {
            game: Game::Totk,
            ..Self::default()
        }
    }

    pub fn configured(&self) -> bool {
        self.cloud_dir.is_some()
            && self.game_dir.is_some()
            && self.user_dir.is_some()
            && self.backup_dir.is_some()
    }

    pub fn validate_state(&self) -> Result<()> {
        ensure!(
            !self.enabled || self.configured(),
            "Paired NX2Apple settings must define every directory"
        );
        ensure!(
            !self.auto_export || self.automatic_paths,
            "Automatic NX2Apple sending requires the selected PC game's managed save paths"
        );
        if let Some(base) = &self.base {
            ensure!(
                self.enabled
                    && base.len() == 32
                    && base
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "Invalid NX2Apple common save state"
            );
        }
        Ok(())
    }

    pub fn set_cloud_dir(&mut self, path: PathBuf) -> Result<()> {
        ensure_safe_path(&path)?;
        ensure!(
            path.is_dir(),
            "Choose this game's iCloud folder containing save.dmsync"
        );
        let raw = read_blob(&path.join("save.dmsync"))?
            .context("Choose the individual iCloud game folder containing save.dmsync, not its parent library")?;
        ensure!(
            Archive::parse(&raw)?.game == self.game,
            "NX2Apple save belongs to another game; choose the {} iCloud folder",
            self.game.name()
        );
        if self.cloud_dir.as_ref() != Some(&path) {
            self.cloud_dir = Some(path);
            self.enabled = false;
            self.base = None;
        }
        Ok(())
    }

    pub fn validate_pairing(&self) -> Result<()> {
        let locations = self.locations()?;
        ensure_no_recovery_at(locations.user)?;
        let _executables = lock_game(locations.kind, locations.game)?;
        Ok(())
    }

    fn locations(&self) -> Result<Locations<'_>> {
        let cloud = self
            .cloud_dir
            .as_deref()
            .context("Choose the NX2Apple save folder")?;
        let game = self
            .game_dir
            .as_deref()
            .context("Install or locate this game in Game setup first")?;
        let user = self
            .user_dir
            .as_deref()
            .context("The game's save profile is not configured")?;
        let backups = self
            .backup_dir
            .as_deref()
            .context("NX2Apple backup storage is not configured")?;
        for path in [cloud, game, user, backups] {
            ensure_safe_path(path)?;
            ensure!(
                !path.try_exists()? || path.is_dir(),
                "Configured directory is unavailable: {}",
                path.display()
            );
        }
        for path in [cloud, game] {
            ensure!(
                path.is_dir(),
                "Configured directory is unavailable: {}",
                path.display()
            );
        }
        for (left, right) in [
            (cloud, user),
            (cloud, game),
            (backups, user),
            (backups, game),
            (backups, cloud),
        ] {
            ensure!(
                !overlap(left, right)?,
                "Keep NX2Apple, game profiles and backup locations separate: {} and {}",
                left.display(),
                right.display()
            );
        }
        ensure!(
            !normalized(game)?.starts_with(normalized(user)?),
            "Select the game's save profile folder, not an ancestor of its game folder"
        );
        let cloud_file = cloud.join("save.dmsync");
        ensure_safe_path(&cloud_file)?;
        Ok(Locations {
            kind: self.game,
            cloud_file,
            game,
            user,
            backups,
        })
    }
}

fn normalized(path: &Path) -> Result<PathBuf> {
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => normalized(
            path.parent()
                .context("NX2Apple directory has no existing ancestor")?,
        )?
        .join(path.file_name().context("NX2Apple directory has no name")?),
        Err(error) => return Err(error).context("Resolving NX2Apple directory"),
    };
    #[cfg(windows)]
    let path = PathBuf::from(
        path.to_str()
            .context("Directory path is not UTF-8")?
            .to_lowercase(),
    );
    Ok(path)
}

fn overlap(left: &Path, right: &Path) -> Result<bool> {
    let left = normalized(left)?;
    let right = normalized(right)?;
    Ok(left.starts_with(&right) || right.starts_with(&left))
}

struct Locations<'a> {
    kind: Game,
    cloud_file: PathBuf,
    game: &'a Path,
    user: &'a Path,
    backups: &'a Path,
}

fn ensure_no_recovery_at(user: &Path) -> Result<()> {
    ensure_safe_path(user)?;
    if !user.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(user)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".nx2apple-recovery-")
        {
            bail!(
                "An interrupted NX2Apple import needs review at {}. Preserve that directory and its verified ZIP; restore matching account/save-tx trees, then move the recovery directory outside the user folder and restart Twilight Sync",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn ensure_no_recovery(settings: &Settings) -> Result<()> {
    if settings.enabled {
        ensure_no_recovery_at(
            settings
                .user_dir
                .as_deref()
                .context("Choose the game's save profile folder")?,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ToCloud,
    ToGame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    Review,
    SyncNow,
    Automatic,
}

impl Direction {
    fn label(self, game: Game) -> &'static str {
        match (self, game) {
            (Self::ToCloud, Game::Longshot) => "Longshot_to_NX2Apple",
            (Self::ToGame, Game::Longshot) => "NX2Apple_to_Longshot",
            (Self::ToCloud, Game::Totk) => "Totk_to_NX2Apple",
            (Self::ToGame, Game::Totk) => "NX2Apple_to_Totk",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SaveInfo {
    pub fingerprint: String,
    pub files: usize,
    pub bytes: usize,
    pub slots: usize,
    pub saved_at: String,
    pub device: String,
    pub summary: Box<crate::totk::Summary>,
}

impl SaveInfo {
    pub fn describe(&self) -> String {
        format!(
            "{} of 6 slots; {} files; {:.2} MiB\nFile/container timestamp: {}\nDevice: {}\nContent: {}",
            self.slots,
            self.files,
            self.bytes as f64 / 1_048_576.0,
            self.saved_at,
            self.device,
            self.fingerprint
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub local: Option<SaveInfo>,
    pub cloud: Option<SaveInfo>,
    pub decision: Decision,
    binding: Settings,
    local_revision: String,
    cloud_revision: Option<String>,
}

impl Preview {
    pub(crate) fn can_send_without_choice(&self, settings: &Settings) -> bool {
        settings.enabled
            && self.binding == *settings
            && self.decision == Decision::Send
            && settings.base.as_ref().is_some_and(|base| {
                self.cloud
                    .as_ref()
                    .is_some_and(|save| &save.fingerprint == base)
                    && self
                        .local
                        .as_ref()
                        .is_some_and(|save| &save.fingerprint != base)
            })
    }

    pub fn message(&self) -> String {
        match self.decision {
            Decision::Matching if self.local.is_none() => {
                "No committed save on either side. Play and save first.".into()
            }
            Decision::Matching => "Complete saves match. No save files or backups were written.".into(),
            Decision::Send => format!("{} has the changed save. Review and send it to NX2Apple.", self.binding.game.name()),
            Decision::Receive => format!("NX2Apple has the changed save. Review and receive it into {}.", self.binding.game.name()),
            Decision::Conflict => {
                "Different save branches. Choose one complete account save; progress is never merged or selected by timestamp.".into()
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Status {
    pub busy: bool,
    pub recovery_pending: bool,
    pub message: String,
    pub preview: Option<Preview>,
}

impl Status {
    pub fn new(settings: &Settings) -> Self {
        let mut state = Self {
            busy: false,
            recovery_pending: false,
            message: if settings.enabled && settings.auto_export {
                "Auto-send is on. PC changes send after the game closes; different branches need your choice."
            } else if settings.enabled {
                "Connected. Auto-send is off; Sync now checks for safe PC changes to send."
            } else {
                "Not connected. Choose this game's iCloud folder to connect."
            }
            .into(),
            preview: None,
        };
        if let Err(error) = ensure_no_recovery(settings) {
            state.recovery_pending = true;
            state.message = format!("NX2Apple recovery needs attention: {error:#}");
        }
        state
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AutoKey {
    settings: Settings,
    local_hash: String,
    installation: PathBuf,
    cloud: Option<(u64, SystemTime)>,
}

#[derive(Default)]
pub(crate) struct AutoExport {
    observed: Option<(AutoKey, Instant)>,
    checked: Option<AutoKey>,
    retry_at: Option<Instant>,
    pub last_error: Option<String>,
}

impl AutoExport {
    pub fn ready(
        &mut self,
        settings: &Settings,
        native: &crate::totk::Status,
        now: Instant,
    ) -> Result<bool> {
        if !settings.enabled
            || !settings.auto_export
            || !native.idle_for_external_sync()
            || !native.installed
            || native.verification_error.is_some()
            || native.local_hash.is_none()
        {
            self.observed = None;
            return Ok(false);
        }
        if self.retry_at.is_some_and(|retry| now < retry) {
            return Ok(false);
        }
        let cloud_file = settings
            .cloud_dir
            .as_ref()
            .context("The NX2Apple iCloud folder is not configured")?
            .join("save.dmsync");
        ensure_safe_path(&cloud_file)?;
        let cloud = match fs::symlink_metadata(&cloud_file) {
            Ok(metadata) => Some((metadata.len(), metadata.modified()?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("Checking NX2Apple cloud-file availability"),
        };
        let key = AutoKey {
            settings: settings.clone(),
            local_hash: native.local_hash.clone().context("No verified PC save")?,
            installation: native
                .install_path
                .clone()
                .context("No verified PC installation")?,
            cloud,
        };
        if self
            .observed
            .as_ref()
            .is_none_or(|(previous, _)| previous != &key)
        {
            self.observed = Some((key, now));
            return Ok(false);
        }
        let (_, stable_since) = self
            .observed
            .as_ref()
            .context("Missing automatic save observation")?;
        if now.saturating_duration_since(*stable_since) < Duration::from_secs(2)
            || self.checked.as_ref() == Some(&key)
        {
            return Ok(false);
        }
        self.checked = Some(key);
        Ok(true)
    }

    pub fn failed(&mut self, now: Instant, detail: String) {
        self.checked = None;
        self.retry_at = Some(now + Duration::from_secs(30));
        self.last_error = Some(detail);
    }
}

pub struct Outcome {
    pub base: String,
    pub backup: Option<PathBuf>,
    pub direction: Direction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: u8,
    path: String,
    data: Arc<[u8]>,
    mtime: i64,
}

fn ignored(path: &str) -> bool {
    path == ".yuzu_save_size" || path.split('/').any(|part| part == ".DS_Store")
}

fn validate_path(path: &str, archive: bool) -> Result<()> {
    let parts: Vec<_> = path.split('/').collect();
    ensure!(
        !path.is_empty() && path.len() < 1024,
        "Invalid NX2Apple save path length"
    );
    if archive {
        ensure!(
            parts.len() >= 2 && parts[0] == "save",
            "Only NX2Apple account saves (save/) are supported"
        );
    }
    for part in parts {
        let stem = part
            .split('.')
            .next()
            .context("Empty save path component")?
            .to_ascii_uppercase();
        ensure!(
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.ends_with(['.', ' '])
                && !part
                    .chars()
                    .any(|c| c.is_control() || r#"<>:"|?*\"#.contains(c))
                && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit()),
            "Unsafe NX2Apple save path: {path:?}"
        );
    }
    Ok(())
}

fn validate_entries(entries: &[Entry]) -> Result<()> {
    ensure!(
        entries.len() <= MAX_ENTRIES,
        "NX2Apple save exceeds 10,000 entries"
    );
    let mut seen = BTreeMap::new();
    let mut total = 0_usize;
    let mut previous: Option<&str> = None;
    for entry in entries {
        validate_path(&entry.path, true)?;
        ensure!(
            matches!(entry.kind, 1 | 2) && (entry.kind == 2 || entry.data.is_empty()),
            "Invalid NX2Apple entry kind or size"
        );
        ensure!(
            !ignored(&entry.path[5..]),
            "NX2Apple container contains emulator or OS metadata"
        );
        ensure!(
            seen.insert(entry.path.to_lowercase(), entry.kind).is_none(),
            "Duplicate or case-colliding NX2Apple save path"
        );
        total = total
            .checked_add(entry.data.len())
            .context("NX2Apple payload size overflow")?;
        ensure!(total <= MAX_PAYLOAD, "NX2Apple save exceeds 512 MiB");
        if let Some(previous) = previous {
            ensure!(
                previous.split('/').cmp(entry.path.split('/')).is_lt(),
                "NX2Apple entries are not in native depth-first order"
            );
        }
        previous = Some(&entry.path);
    }
    for entry in entries {
        let parts: Vec<_> = entry.path.split('/').collect();
        for length in 2..parts.len() {
            ensure!(
                seen.get(&parts[..length].join("/").to_lowercase()) == Some(&1),
                "NX2Apple save has a missing directory or file/directory collision"
            );
        }
    }
    Ok(())
}

fn record(entry: &Entry) -> Result<[u8; 24]> {
    let mut header = [0; 24];
    header[0] = entry.kind;
    header[2..4].copy_from_slice(&u16::try_from(entry.path.len())?.to_le_bytes());
    header[8..16].copy_from_slice(&u64::try_from(entry.data.len())?.to_le_bytes());
    header[16..24].copy_from_slice(&entry.mtime.to_le_bytes());
    Ok(header)
}

fn fingerprint(entries: &[Entry]) -> Result<Option<String>> {
    let mut digest = Sha256::new();
    let mut files = 0;
    for entry in entries {
        digest.update(&record(entry)?[..16]);
        digest.update(entry.path.as_bytes());
        digest.update(&entry.data);
        files += usize::from(entry.kind == 2);
    }
    Ok((files != 0).then(|| hex::encode(digest.finalize())[..32].to_owned()))
}

fn save_summary(game: Game, entries: &[Entry]) -> Result<crate::totk::Summary> {
    let files = entries
        .iter()
        .filter(|entry| entry.kind == 2)
        .map(|entry| (&entry.path[5..], entry.data.as_ref()))
        .collect();
    crate::totk::summary_files(&files, game.native())
        .context("NX2Apple save metadata verification failed; no progress was replaced")
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(size)
            .context("NX2Apple record length overflow")?;
        let bytes = self
            .bytes
            .get(self.offset..end)
            .context("Truncated NX2Apple container")?;
        self.offset = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }
}

struct Archive {
    game: Game,
    entries: Vec<Entry>,
    device: String,
    saved: i64,
    fingerprint: String,
    summary: crate::totk::Summary,
}

impl Archive {
    fn parse(raw: &[u8]) -> Result<Self> {
        ensure!(
            (HEADER_SIZE + END.len()..=MAX_CONTAINER).contains(&raw.len()),
            "Invalid NX2Apple container size"
        );
        let mut reader = Reader {
            bytes: raw,
            offset: 0,
        };
        ensure!(
            reader.take(8)? == MAGIC && u32::from_le_bytes(reader.array()?) == 1,
            "Unsupported NX2Apple .dmsync signature or version"
        );
        let count = usize::try_from(u32::from_le_bytes(reader.array()?))?;
        ensure!(count <= MAX_ENTRIES, "NX2Apple save exceeds 10,000 entries");
        let expected = std::str::from_utf8(reader.take(32)?)?
            .trim_end_matches('\0')
            .to_owned();
        let saved = i64::from_le_bytes(reader.array()?);
        let game = Game::from_title(cstring(reader.take(24)?)?)?;
        let device = cstring(reader.take(64)?)?.to_owned();
        ensure!(
            !device.chars().any(char::is_control),
            "Invalid NX2Apple device label"
        );
        let mut entries = Vec::with_capacity(count);
        let mut total = 0_usize;
        for _ in 0..count {
            let kind = reader.take(1)?[0];
            ensure!(reader.take(1)? == [0], "Unknown NX2Apple record flags");
            let path_size = usize::from(u16::from_le_bytes(reader.array()?));
            let guest_size = u16::from_le_bytes(reader.array()?);
            ensure!(
                guest_size == 0,
                "NX2Apple guest-name attributes cannot be preserved on Windows"
            );
            ensure!(reader.take(2)? == [0, 0], "Unknown NX2Apple reserved bytes");
            let size = usize::try_from(u64::from_le_bytes(reader.array()?))?;
            let mtime = i64::from_le_bytes(reader.array()?);
            ensure!(
                (1..1024).contains(&path_size) && matches!(kind, 1 | 2) && (kind == 2 || size == 0),
                "Invalid NX2Apple record kind or size"
            );
            total = total
                .checked_add(size)
                .context("NX2Apple payload size overflow")?;
            ensure!(total <= MAX_PAYLOAD, "NX2Apple save exceeds 512 MiB");
            let path = std::str::from_utf8(reader.take(path_size)?)?.to_owned();
            let data = Arc::from(reader.take(size)?);
            entries.push(Entry {
                kind,
                path,
                data,
                mtime,
            });
        }
        ensure!(
            reader.take(8)? == END && reader.offset == raw.len(),
            "Missing NX2Apple end marker or unexpected trailing bytes"
        );
        validate_entries(&entries)?;
        let actual = fingerprint(&entries)?.context("Refusing an empty NX2Apple account save")?;
        ensure!(
            actual == expected,
            "NX2Apple content checksum does not match"
        );
        let summary = save_summary(game, &entries)?;
        Ok(Self {
            game,
            entries,
            device,
            saved,
            fingerprint: actual,
            summary,
        })
    }

    fn build_for(game: Game, entries: Vec<Entry>, device: &str) -> Result<Self> {
        validate_entries(&entries)?;
        let fingerprint = fingerprint(&entries)?
            .context("No committed game save files; refusing an empty export")?;
        let summary = save_summary(game, &entries)?;
        let saved = entries
            .iter()
            .filter(|entry| entry.kind == 2)
            .map(|entry| entry.mtime)
            .max()
            .unwrap_or(0)
            .max(0);
        Ok(Self {
            game,
            entries,
            device: device.into(),
            saved,
            fingerprint,
            summary,
        })
    }

    #[cfg(test)]
    fn build(entries: Vec<Entry>, device: &str) -> Result<Self> {
        Self::build_for(Game::Longshot, entries, device)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut raw = Vec::new();
        raw.extend_from_slice(MAGIC);
        raw.extend_from_slice(&1_u32.to_le_bytes());
        raw.extend_from_slice(&u32::try_from(self.entries.len())?.to_le_bytes());
        raw.extend_from_slice(self.fingerprint.as_bytes());
        raw.extend_from_slice(&self.saved.to_le_bytes());
        raw.extend_from_slice(&string_field::<24>(self.game.title()));
        raw.extend_from_slice(&string_field::<64>(&self.device));
        for entry in &self.entries {
            raw.extend_from_slice(&record(entry)?);
            raw.extend_from_slice(entry.path.as_bytes());
            raw.extend_from_slice(&entry.data);
        }
        raw.extend_from_slice(END);
        Self::parse(&raw)?;
        Ok(raw)
    }

    fn info(&self) -> Result<SaveInfo> {
        let saved_at = time::OffsetDateTime::from_unix_timestamp(self.saved)
            .context("NX2Apple save timestamp is outside the supported range")?
            .format(&time::format_description::well_known::Rfc3339)?;
        Ok(SaveInfo {
            fingerprint: self.fingerprint.clone(),
            files: self.entries.iter().filter(|entry| entry.kind == 2).count(),
            bytes: self.entries.iter().map(|entry| entry.data.len()).sum(),
            slots: (0..6)
                .filter(|number| {
                    self.entries.iter().any(|entry| {
                        entry.kind == 2
                            && entry.path.starts_with(&format!("save/slot_{number:02}/"))
                    })
                })
                .count(),
            saved_at,
            device: self.device.clone(),
            summary: Box::new(self.summary.clone()),
        })
    }
}

fn cstring(bytes: &[u8]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .context("Unterminated NX2Apple header string")?;
    Ok(std::str::from_utf8(&bytes[..end])?)
}

fn string_field<const N: usize>(value: &str) -> [u8; N] {
    let mut end = value.len().min(N - 1);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut bytes = [0; N];
    bytes[..end].copy_from_slice(&value.as_bytes()[..end]);
    bytes
}

fn nanos(value: SystemTime) -> Result<i128> {
    match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => Ok(i128::try_from(duration.as_nanos())?),
        Err(error) => Ok(-i128::try_from(error.duration().as_nanos())?),
    }
}

fn same_metadata(left: &fs::Metadata, right: &fs::Metadata) -> Result<bool> {
    Ok(left.file_type() == right.file_type()
        && left.len() == right.len()
        && left.modified()? == right.modified()?)
}

struct Tree {
    exists: bool,
    entries: Vec<Entry>,
    revision: String,
}

impl Tree {
    fn read(root: &Path) -> Result<Self> {
        ensure_safe_path(root)?;
        if !root.try_exists()? {
            return Ok(Self {
                exists: false,
                entries: Vec::new(),
                revision: sha256(b"absent"),
            });
        }
        ensure!(
            root.is_dir(),
            "Game save location must be a directory: {}",
            root.display()
        );
        let mut entries = Vec::new();
        let mut revision = Sha256::new();
        let mut total = 0;
        walk(root, "", &mut entries, &mut revision, &mut total)?;
        Ok(Self {
            exists: true,
            entries,
            revision: hex::encode(revision.finalize()),
        })
    }

    fn native_entries(&self) -> Vec<Entry> {
        self.entries
            .iter()
            .filter(|entry| !ignored(&entry.path))
            .map(|entry| Entry {
                path: format!("save/{}", entry.path),
                ..entry.clone()
            })
            .collect()
    }
}

fn walk(
    directory: &Path,
    relative: &str,
    entries: &mut Vec<Entry>,
    revision: &mut Sha256,
    total: &mut usize,
) -> Result<()> {
    ensure_safe_path(directory)?;
    let before = fs::symlink_metadata(directory)?;
    revision.update(nanos(before.modified()?)?.to_le_bytes());
    let mut children = fs::read_dir(directory)?
        .map(|entry| {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Game save filename is not UTF-8"))?;
            Ok((name, entry.path()))
        })
        .collect::<Result<Vec<_>>>()?;
    children.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, path) in children {
        let name = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        validate_path(&name, false)?;
        ensure!(
            entries.len() < MAX_ENTRIES,
            "Game save tree exceeds 10,000 entries"
        );
        ensure_safe_path(&path)?;
        let first = fs::symlink_metadata(&path)?;
        ensure!(
            first.is_dir() || first.is_file(),
            "Game save contains a special file"
        );
        let modified = nanos(first.modified()?)?;
        let kind = if first.is_dir() { 1 } else { 2 };
        let data: Arc<[u8]> = if kind == 1 {
            Arc::from([])
        } else {
            let size = usize::try_from(first.len())?;
            *total = total
                .checked_add(size)
                .context("Game save tree size overflow")?;
            ensure!(*total <= MAX_PAYLOAD, "Game save tree exceeds 512 MiB");
            let mut data = Vec::new();
            File::open(&path)?
                .take(u64::try_from(size)? + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() == size && same_metadata(&first, &fs::symlink_metadata(&path)?)?,
                "Game save changed while reading"
            );
            Arc::from(data)
        };
        revision.update([kind]);
        revision.update(u64::try_from(name.len())?.to_le_bytes());
        revision.update(name.as_bytes());
        revision.update(modified.to_le_bytes());
        revision.update(u64::try_from(data.len())?.to_le_bytes());
        revision.update(Sha256::digest(&data));
        entries.push(Entry {
            kind,
            path: name.clone(),
            data,
            mtime: i64::try_from(modified.div_euclid(1_000_000_000))?,
        });
        if kind == 1 {
            walk(&path, &name, entries, revision, total)?;
        }
        ensure_safe_path(&path)?;
        ensure!(
            same_metadata(&first, &fs::symlink_metadata(&path)?)?,
            "Game save changed while scanning"
        );
    }
    ensure!(
        before.modified()? == fs::symlink_metadata(directory)?.modified()?,
        "Game save directory changed while scanning"
    );
    Ok(())
}

struct Profile {
    game: Game,
    identity: Option<[u8; 16]>,
    journal_path: PathBuf,
    save: Tree,
    journal: Tree,
    effective: Tree,
    source: PathBuf,
    revision: String,
}

fn account_name(identity: [u8; 16]) -> String {
    format!("{:032x}", u128::from_le_bytes(identity))
}

#[cfg(test)]
fn account() -> String {
    account_name(crate::triforce::ACCOUNT.to_le_bytes())
}

impl Profile {
    fn read(user: &Path, game: Game) -> Result<Self> {
        ensure_no_recovery_at(user)?;
        let identity = game.native().account(user)?;
        let save_root = user.join("save");
        let save_path = match identity {
            Some(identity) => save_root.join(account_name(identity)),
            None => save_root.clone(),
        };
        let journal_path = match game {
            Game::Longshot => user.join("save-tx").join(account_name(
                identity.context("Longshot account is missing")?,
            )),
            Game::Totk => user.join("save-tx"),
        };
        let mut save = Tree::read(&save_path)?;
        let journal = Tree::read(&journal_path)?;
        if identity.is_none() {
            ensure!(
                save.entries.is_empty() && journal.entries.is_empty(),
                "TotK saves or transactions exist without account.uid; restore the local identity before syncing"
            );
            save.exists = false;
        }
        let mut ready = BTreeMap::new();
        for entry in &journal.entries {
            if entry.kind != 1 || entry.path.contains('/') {
                continue;
            }
            if let Some(number) = entry.path.strip_prefix("ready-")
                && !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
            {
                let maximum_digits = if game == Game::Totk { 10 } else { 9 };
                if game == Game::Longshot && number.len() > maximum_digits {
                    continue;
                }
                ensure!(
                    number.len() <= maximum_digits,
                    "Unsupported TotK finished-commit number"
                );
                let number: u32 = number.parse()?;
                if number != 0 {
                    ensure!(
                        ready.insert(number, &entry.path).is_none(),
                        "Ambiguous game finished-commit numbers"
                    );
                }
            }
        }
        let selected = ready
            .last_key_value()
            .map(|(_, path)| path.as_str())
            .or_else(|| {
                (!save.exists
                    && journal
                        .entries
                        .iter()
                        .any(|entry| entry.kind == 1 && entry.path == "old"))
                .then_some("old")
            });
        let (source, effective) = if let Some(selected) = selected {
            let prefix = format!("{selected}/");
            let entries = journal
                .entries
                .iter()
                .filter_map(|entry| {
                    entry.path.strip_prefix(&prefix).map(|path| Entry {
                        path: path.into(),
                        ..entry.clone()
                    })
                })
                .collect();
            (
                journal_path.join(selected),
                Tree {
                    exists: true,
                    entries,
                    revision: journal.revision.clone(),
                },
            )
        } else {
            (
                save_path,
                Tree {
                    exists: save.exists,
                    entries: save.entries.clone(),
                    revision: save.revision.clone(),
                },
            )
        };
        let revision =
            sha256(format!("{}:{}:{:?}", save.revision, journal.revision, identity).as_bytes());
        Ok(Self {
            game,
            identity,
            journal_path,
            save,
            journal,
            effective,
            source,
            revision,
        })
    }

    fn verify(&self, user: &Path) -> Result<()> {
        ensure!(
            Self::read(user, self.game)?.revision == self.revision,
            "Game account, save or journal changed since preview; close the game and check again"
        );
        Ok(())
    }
}

fn read_blob(path: &Path) -> Result<Option<Vec<u8>>> {
    ensure_safe_path(path)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).context("Opening NX2Apple save; keep save.dmsync available offline");
        }
    };
    let first = file.metadata()?;
    ensure!(
        first.is_file() && first.len() <= MAX_CONTAINER as u64,
        "Invalid or oversized NX2Apple save file"
    );
    let mut raw = Vec::new();
    file.take(MAX_CONTAINER as u64 + 1).read_to_end(&mut raw)?;
    ensure_safe_path(path)?;
    ensure!(
        raw.len() as u64 == first.len() && same_metadata(&first, &fs::symlink_metadata(path)?)?,
        "NX2Apple file changed while reading; wait for iCloud to finish syncing"
    );
    Ok(Some(raw))
}

fn lock_game(kind: Game, game: &Path) -> Result<Vec<File>> {
    kind.native().ensure_stopped()?;
    let mut handles = Vec::new();
    let candidates = match kind {
        Game::Longshot => vec![
            game.join("longshot.exe"),
            game.join("bin").join("longshot.exe"),
        ],
        Game::Totk => vec![game.join("totk.exe")],
    };
    for path in candidates {
        ensure_safe_path(&path)?;
        if !path.try_exists()? {
            continue;
        }
        ensure!(path.is_file(), "Game executable is not a file");
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let file = options.open(&path).with_context(|| {
            format!(
                "Close {}; cannot exclusively protect its executable: {}",
                kind.name(),
                path.display()
            )
        })?;
        #[cfg(not(windows))]
        fs2::FileExt::try_lock_exclusive(&file)?;
        handles.push(file);
    }
    ensure!(
        !handles.is_empty(),
        "No {} executable in the selected game folder",
        kind.name()
    );
    Ok(handles)
}

struct Prepared {
    profile: Profile,
    local: Option<Archive>,
    cloud: Option<Archive>,
    cloud_raw: Option<Vec<u8>>,
}

impl Prepared {
    fn read(locations: &Locations<'_>, device: &str) -> Result<Self> {
        let profile = Profile::read(locations.user, locations.kind)?;
        let entries = profile.effective.native_entries();
        validate_entries(&entries)?;
        let local = if fingerprint(&entries)?.is_some() {
            Some(Archive::build_for(
                locations.kind,
                entries,
                &format!("Windows {} ({device})", locations.kind.name()),
            )?)
        } else {
            None
        };
        let cloud_raw = read_blob(&locations.cloud_file)?;
        let cloud = cloud_raw.as_deref().map(Archive::parse).transpose()?;
        ensure!(
            cloud
                .as_ref()
                .is_none_or(|save| save.game == locations.kind),
            "NX2Apple save belongs to another game; choose the matching game's save folder"
        );
        profile.verify(locations.user)?;
        Ok(Self {
            profile,
            local,
            cloud,
            cloud_raw,
        })
    }

    fn preview(&self, settings: &Settings) -> Result<Preview> {
        Ok(Preview {
            decision: sync_policy::reconcile(
                self.local.as_ref().map(|save| save.fingerprint.as_str()),
                self.cloud.as_ref().map(|save| save.fingerprint.as_str()),
                settings.base.as_deref(),
            ),
            local: self.local.as_ref().map(Archive::info).transpose()?,
            cloud: self.cloud.as_ref().map(Archive::info).transpose()?,
            binding: settings.clone(),
            local_revision: self.profile.revision.clone(),
            cloud_revision: self.cloud_raw.as_deref().map(sha256),
        })
    }

    fn verify(&self, locations: &Locations<'_>) -> Result<()> {
        self.profile.verify(locations.user)?;
        ensure!(
            read_blob(&locations.cloud_file)? == self.cloud_raw,
            "NX2Apple save changed since preview; wait for iCloud and check again"
        );
        Ok(())
    }
}

pub fn preview(settings: &Settings, device: &str) -> Result<Preview> {
    ensure!(settings.enabled, "Pair NX2Apple before checking its saves");
    let locations = settings.locations()?;
    let _executables = lock_game(locations.kind, locations.game)?;
    Prepared::read(&locations, device)?.preview(settings)
}

pub fn sync(
    settings: &Settings,
    expected: &Preview,
    direction: Direction,
    device: &str,
) -> Result<Outcome> {
    ensure!(settings.enabled, "Pair NX2Apple before syncing");
    let locations = settings.locations()?;
    let _executables = lock_game(locations.kind, locations.game)?;
    let prepared = Prepared::read(&locations, device)?;
    ensure!(
        prepared.preview(settings)? == *expected,
        "NX2Apple paths or saves changed since approval; check both saves again"
    );
    let incoming = match direction {
        Direction::ToCloud => prepared
            .local
            .as_ref()
            .context("No committed game save to export")?,
        Direction::ToGame => prepared
            .cloud
            .as_ref()
            .context("No NX2Apple save.dmsync to receive")?,
    };
    if expected.decision == Decision::Matching {
        return Ok(Outcome {
            base: incoming.fingerprint.clone(),
            backup: None,
            direction,
        });
    }
    let raw = match direction {
        Direction::ToCloud => incoming.encode()?,
        Direction::ToGame => prepared
            .cloud_raw
            .as_ref()
            .context("NX2Apple container disappeared")?
            .clone(),
    };
    let backup = make_backup(&locations, &prepared, direction, &raw)?;
    let result = match direction {
        Direction::ToCloud => publish(&locations, &raw, || prepared.verify(&locations)),
        Direction::ToGame => install(&locations, &prepared.profile, incoming, || {
            prepared.verify(&locations)
        }),
    };
    result.with_context(|| format!("Verified NX2Apple backup retained at {}", backup.display()))?;
    crate::files::atomic_write(
        &backup.with_extension("json"),
        &serde_json::to_vec_pretty(&serde_json::json!({
            "status": "completed",
            "direction": direction.label(locations.kind),
            "game": locations.kind,
            "title_id": locations.kind.title(),
            "local_account": locations.kind.native().account(locations.user)?.map(account_name),
            "backup": backup,
            "incoming_container_sha256": sha256(&raw),
            "common_fingerprint": incoming.fingerprint,
            "destination_bytes_verified": true,
            "remote_icloud_delivery_verified": false,
        }))?,
    )
    .context("Save bytes synchronized, but the backup completion record could not be written")?;
    Ok(Outcome {
        base: incoming.fingerprint.clone(),
        backup: Some(backup),
        direction,
    })
}

fn make_backup(
    locations: &Locations<'_>,
    prepared: &Prepared,
    direction: Direction,
    incoming: &[u8],
) -> Result<PathBuf> {
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "status": "prepared",
        "direction": direction.label(locations.kind),
        "game": locations.kind,
        "title_id": locations.kind.title(),
        "local_account": prepared.profile.identity.map(account_name),
        "game_profile": locations.user,
        "effective_source": prepared.profile.source,
        "icloud_save": locations.cloud_file,
        "incoming_container_sha256": sha256(incoming),
        "previous_cloud_sha256": prepared.cloud_raw.as_deref().map(sha256),
    }))?;
    let mut payload = vec![
        ("incoming/save.dmsync".into(), Some(incoming)),
        ("backup-manifest.json".into(), Some(manifest.as_slice())),
    ];
    if direction == Direction::ToGame {
        if locations.kind == Game::Totk
            && let Some(identity) = &prepared.profile.identity
        {
            payload.push((
                "before/totk-profile/account.uid".into(),
                Some(identity.as_slice()),
            ));
        }
        for (name, tree) in [
            ("save", &prepared.profile.save),
            ("save-tx", &prepared.profile.journal),
        ] {
            if tree.exists {
                let prefix = if name == "save" || locations.kind == Game::Longshot {
                    format!(
                        "before/{}/{name}/{}/",
                        locations.kind.backup_profile(),
                        account_name(
                            prepared
                                .profile
                                .identity
                                .context("Saved account identity is missing")?
                        )
                    )
                } else {
                    format!("before/{}/{name}/", locations.kind.backup_profile())
                };
                payload.push((prefix.clone(), None));
                for entry in &tree.entries {
                    let name = format!(
                        "{prefix}{}{}",
                        entry.path,
                        if entry.kind == 1 { "/" } else { "" }
                    );
                    payload.push((name, (entry.kind == 2).then_some(entry.data.as_ref())));
                }
            }
        }
    } else if let Some(previous) = &prepared.cloud_raw {
        payload.push(("before/save.dmsync".into(), Some(previous.as_slice())));
    }
    ensure_safe_path(locations.backups)?;
    fs::create_dir_all(locations.backups)?;
    ensure_safe_path(locations.backups)?;
    let mut temporary = NamedTempFile::new_in(locations.backups)?;
    {
        let mut writer = ZipWriter::new(temporary.as_file_mut());
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in &payload {
            if let Some(data) = data {
                writer.start_file(name, options)?;
                writer.write_all(data)?;
            } else {
                writer.add_directory(name, options)?;
            }
        }
        writer.finish()?;
    }
    temporary.as_file().sync_all()?;
    let mut check = ZipArchive::new(temporary.reopen()?)?;
    ensure!(
        check.len() == payload.len(),
        "NX2Apple backup entry count changed"
    );
    for (name, expected) in &payload {
        let mut entry = check.by_name(name)?;
        if let Some(expected) = expected {
            let mut actual = Vec::new();
            entry
                .by_ref()
                .take(u64::try_from(expected.len())? + 1)
                .read_to_end(&mut actual)?;
            ensure!(
                actual == *expected,
                "NX2Apple backup bytes do not match: {name}"
            );
        } else {
            ensure!(
                entry.is_dir(),
                "NX2Apple backup directory was not preserved"
            );
        }
    }
    drop(check);
    let path = locations.backups.join(format!(
        "nx2apple-{}-{:016x}-{}.zip",
        time::OffsetDateTime::now_utc().unix_timestamp_nanos(),
        rand::random::<u64>(),
        direction.label(locations.kind)
    ));
    ensure_safe_path(&path)?;
    temporary
        .persist_noclobber(&path)
        .map_err(|error| error.error)
        .context("Retaining the verified NX2Apple backup")?;
    Ok(path)
}

fn entry_path(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn modified_time(seconds: i64) -> Result<SystemTime> {
    if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    }
    .context("NX2Apple modification time is outside the filesystem range")
}

fn write_tree(root: &Path, entries: &[Entry]) -> Result<()> {
    fs::create_dir(root)?;
    for entry in entries {
        let path = entry_path(root, &entry.path);
        ensure_safe_path(&path)?;
        if entry.kind == 1 {
            fs::create_dir_all(path)?;
        } else {
            fs::create_dir_all(path.parent().context("NX2Apple save has no parent")?)?;
            let mut file = File::create_new(&path)?;
            file.write_all(&entry.data)?;
            file.set_times(fs::FileTimes::new().set_modified(modified_time(entry.mtime)?))?;
            file.sync_all()?;
        }
    }
    for entry in entries.iter().rev().filter(|entry| entry.kind == 1) {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.access_mode(0x100).custom_flags(0x02000000);
        }
        options
            .open(entry_path(root, &entry.path))?
            .set_times(fs::FileTimes::new().set_modified(modified_time(entry.mtime)?))?;
    }
    Ok(())
}

fn install(
    locations: &Locations<'_>,
    profile: &Profile,
    incoming: &Archive,
    guard: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut wanted: Vec<_> = incoming
        .entries
        .iter()
        .map(|entry| Entry {
            path: entry.path[5..].into(),
            ..entry.clone()
        })
        .collect();
    let directories: BTreeSet<_> = wanted
        .iter()
        .filter(|entry| entry.kind == 1)
        .map(|entry| entry.path.clone())
        .collect();
    wanted.extend(
        profile
            .effective
            .entries
            .iter()
            .filter(|entry| {
                if !ignored(&entry.path) {
                    return false;
                }
                let parts: Vec<_> = entry.path.split('/').collect();
                (1..parts.len()).all(|length| {
                    let ancestor = parts[..length].join("/");
                    ignored(&ancestor) || directories.contains(&ancestor)
                })
            })
            .cloned(),
    );
    ensure_safe_path(locations.user)?;
    fs::create_dir_all(locations.user)?;
    ensure_safe_path(locations.user)?;
    let stage = tempfile::Builder::new()
        .prefix(".nx2apple-stage-")
        .tempdir_in(locations.user)?;
    let prepared = stage.path().join("account");
    write_tree(&prepared, &wanted)?;
    ensure!(
        fingerprint(&Tree::read(&prepared)?.native_entries())?.as_deref()
            == Some(&incoming.fingerprint),
        "Staged NX2Apple save checksum does not match"
    );
    let mut identity = profile.identity.unwrap_or_else(rand::random::<[u8; 16]>);
    while identity.iter().all(|byte| *byte == 0) {
        identity = rand::random();
    }
    let mut new_identity = if locations.kind == Game::Totk && profile.identity.is_none() {
        let mut file = NamedTempFile::new_in(locations.user)?;
        file.write_all(&identity)?;
        file.as_file().sync_all()?;
        Some(file)
    } else {
        None
    };
    guard()?;
    let destination = locations.user.join("save").join(account_name(identity));
    let journal = &profile.journal_path;
    fs::create_dir_all(destination.parent().context("Game save has no parent")?)?;
    let rollback = tempfile::Builder::new()
        .prefix(".nx2apple-recovery-")
        .tempdir_in(locations.user)?
        .keep();
    crate::files::atomic_write(
        &rollback.join("operation.json"),
        &serde_json::to_vec_pretty(&serde_json::json!({
            "game": locations.kind,
            "local_account": account_name(identity),
            "created_identity": new_identity.is_some(),
        }))?,
    )?;
    let mut moved = Vec::new();
    let mut installed = false;
    let mut identity_installed = false;
    let result = (|| -> Result<()> {
        // A finished journal left behind can undo an otherwise successful import.
        for (path, name, existed) in [
            (&destination, "save", profile.save.exists),
            (journal, "save-tx", profile.journal.exists),
        ] {
            if existed {
                let retained = rollback.join(name);
                fs::rename(path, &retained)?;
                moved.push((path.clone(), retained));
            }
        }
        fs::rename(&prepared, &destination)?;
        installed = true;
        if let Some(file) = new_identity.take() {
            let path = locations.user.join("account.uid");
            ensure_safe_path(&path)?;
            file.persist_noclobber(path)
                .map_err(|error| error.error)
                .context(
                    "Creating TotK's local account identity without replacing an existing identity",
                )?;
            identity_installed = true;
        }
        ensure!(
            locations.kind.native().account(locations.user)? == Some(identity),
            "The local game account changed during NX2Apple import"
        );
        ensure!(
            fingerprint(&Tree::read(&destination)?.native_entries())?.as_deref()
                == Some(&incoming.fingerprint),
            "Installed NX2Apple save checksum does not match"
        );
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        if identity_installed {
            match crate::totk::read_account(locations.user) {
                Ok(Some(current)) if current == identity => {
                    if let Err(error) = fs::remove_file(locations.user.join("account.uid")) {
                        failures.push(format!(
                            "Cannot restore the previously absent account identity: {error}"
                        ));
                    }
                }
                Ok(_) => failures.push(
                    "TotK's account identity changed during recovery; it was retained".into(),
                ),
                Err(error) => failures.push(format!(
                    "Cannot inspect the account identity during recovery: {error:#}"
                )),
            }
        }
        if installed && let Err(error) = fs::rename(&destination, rollback.join("failed-import")) {
            failures.push(format!("Cannot retain failed replacement: {error}"));
        }
        for (original, retained) in moved.iter().rev() {
            match original.try_exists() {
                Ok(false) => {
                    if let Err(error) = fs::rename(retained, original) {
                        failures.push(format!("Cannot restore {}: {error}", original.display()));
                    }
                }
                Ok(true) => failures.push(format!(
                    "Destination appeared during recovery: {}",
                    original.display()
                )),
                Err(error) => {
                    failures.push(format!("Cannot inspect recovery destination: {error}"))
                }
            }
        }
        if !failures.is_empty() {
            return Err(error).context(format!(
                "Manual recovery required at {}: {}",
                rollback.display(),
                failures.join("; ")
            ));
        }
        fs::remove_dir_all(&rollback).with_context(|| {
            format!(
                "Original saves restored, but recovery cleanup failed at {}",
                rollback.display()
            )
        })?;
        return Err(error).context(
            "NX2Apple import failed; the original account save and journal were restored",
        );
    }
    fs::remove_dir_all(&rollback).with_context(|| {
        format!(
            "NX2Apple import verified, but an extra recovery copy remains at {}",
            rollback.display()
        )
    })?;
    Ok(())
}

fn publish(
    locations: &Locations<'_>,
    incoming: &[u8],
    guard: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let parent = locations
        .cloud_file
        .parent()
        .context("NX2Apple save file has no parent")?;
    let mut stage = NamedTempFile::new_in(parent)?;
    stage.write_all(incoming)?;
    stage.as_file().sync_all()?;
    ensure!(
        read_blob(stage.path())?.as_deref() == Some(incoming),
        "Staged NX2Apple cloud bytes do not match"
    );
    Archive::parse(incoming)?;
    guard()?;
    ensure_safe_path(&locations.cloud_file)?;
    stage
        .persist(&locations.cloud_file)
        .map_err(|error| error.error)
        .context("Publishing NX2Apple save.dmsync")?;
    ensure!(
        read_blob(&locations.cloud_file)?.as_deref() == Some(incoming),
        "NX2Apple file changed after publishing; inspect the verified backup before retrying"
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TOTK_ACCOUNT: u128 = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff01;

    pub(crate) struct Fixture {
        pub temp: tempfile::TempDir,
        pub settings: Settings,
    }

    fn seed(root: &Path, marker: u8) -> Result<()> {
        fs::create_dir_all(root)?;
        fs::write(root.join("account.sav"), [marker; 32])?;
        fs::write(root.join("option.sav"), [marker; 64])?;
        for number in 0..6 {
            let slot = root.join(format!("slot_{number:02}"));
            fs::create_dir_all(&slot)?;
            fs::write(slot.join("progress.sav"), [marker, number, 1, 2])?;
            fs::write(slot.join("caption.sav"), [marker, number])?;
        }
        Ok(())
    }

    impl Fixture {
        pub(crate) fn new(marker: u8) -> Result<Self> {
            Self::for_game(Game::Longshot, marker)
        }

        pub(crate) fn for_game(kind: Game, marker: u8) -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let game = temp.path().join("game");
            let user = temp.path().join("chosen-user");
            let cloud = temp.path().join("cloud");
            let backups = temp.path().join("backups");
            for path in [&game, &user, &cloud, &backups] {
                fs::create_dir(path)?;
            }
            let identity = match kind {
                Game::Longshot => {
                    fs::create_dir(game.join("bin"))?;
                    fs::write(
                        game.join("bin").join("longshot.exe"),
                        b"synthetic fixture, never executed",
                    )?;
                    crate::triforce::ACCOUNT.to_le_bytes()
                }
                Game::Totk => {
                    fs::write(game.join("totk.exe"), b"synthetic fixture, never executed")?;
                    let identity = TOTK_ACCOUNT.to_le_bytes();
                    fs::write(user.join("account.uid"), identity)?;
                    identity
                }
            };
            seed(&user.join("save").join(account_name(identity)), marker)?;
            Ok(Self {
                temp,
                settings: Settings {
                    game: kind,
                    enabled: true,
                    cloud_dir: Some(cloud),
                    game_dir: Some(game),
                    user_dir: Some(user),
                    backup_dir: Some(backups),
                    automatic_paths: false,
                    auto_export: false,
                    base: None,
                },
            })
        }

        pub(crate) fn cloud(&self, marker: u8) -> Result<()> {
            let source = self.temp.path().join(format!("apple-{marker}"));
            seed(&source, marker)?;
            let archive = Archive::build_for(
                self.settings.game,
                Tree::read(&source)?.native_entries(),
                "Apple fixture",
            )?;
            fs::write(self.settings.locations()?.cloud_file, archive.encode()?)?;
            Ok(())
        }
    }

    #[test]
    fn automatic_checks_wait_for_stable_closed_game_saves_and_back_off_after_failure() -> Result<()>
    {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        fixture.cloud(2)?;
        let mut settings = fixture.settings.clone();
        settings.automatic_paths = true;
        settings.auto_export = true;
        let mut native = crate::totk::Status {
            installed: true,
            install_path: settings.game_dir.clone(),
            local_hash: Some("a".repeat(64)),
            ..crate::totk::Status::default()
        };
        let mut automatic = AutoExport::default();
        let start = Instant::now();
        assert!(!automatic.ready(&settings, &native, start)?);
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(1))?);
        assert!(automatic.ready(&settings, &native, start + Duration::from_secs(2))?);
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(20))?);
        automatic.failed(
            start + Duration::from_secs(20),
            "iCloud is unavailable".into(),
        );
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(49))?);
        assert!(automatic.ready(&settings, &native, start + Duration::from_secs(50))?);
        native.running = true;
        native.local_hash = Some("b".repeat(64));
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(60))?);
        native.running = false;
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(70))?);
        assert!(automatic.ready(&settings, &native, start + Duration::from_secs(72))?);
        settings.auto_export = false;
        assert!(!automatic.ready(&settings, &native, start + Duration::from_secs(80))?);
        Ok(())
    }

    #[test]
    fn cloud_selection_requires_a_valid_save_for_the_selected_game() -> Result<()> {
        for game in [Game::Longshot, Game::Totk] {
            let fixture = Fixture::for_game(game, 1)?;
            let cloud = fixture
                .settings
                .cloud_dir
                .clone()
                .context("Missing cloud folder")?;
            let mut settings = Settings {
                game,
                ..Settings::default()
            };
            assert!(settings.set_cloud_dir(cloud.clone()).is_err());
            fs::write(cloud.join("save.dmsync"), b"not a DMSYNC save")?;
            assert!(settings.set_cloud_dir(cloud.clone()).is_err());
            assert!(settings.cloud_dir.is_none());
            fixture.cloud(2)?;
            settings.set_cloud_dir(cloud.clone())?;
            assert_eq!(settings.cloud_dir, Some(cloud));
            let other = Fixture::for_game(
                if game == Game::Longshot {
                    Game::Totk
                } else {
                    Game::Longshot
                },
                3,
            )?;
            other.cloud(3)?;
            let before = settings.clone();
            assert!(
                settings
                    .set_cloud_dir(
                        other
                            .settings
                            .cloud_dir
                            .clone()
                            .context("Missing other cloud folder")?
                    )
                    .is_err()
            );
            assert_eq!(settings, before);
        }
        Ok(())
    }

    #[test]
    fn decoded_nx_previews_match_pc_details_without_using_dates_to_resolve_conflicts() -> Result<()>
    {
        for (game, hearts, rupees, seconds, date) in [
            (Game::Longshot, 12.0, 888, 146_558, "2026-11-17 01:20"),
            (Game::Totk, 4.0, 81, 18_293, "2026-11-04 14:01"),
        ] {
            let fixture = Fixture::for_game(game, 1)?;
            fixture.cloud(9)?;
            let locations = fixture.settings.locations()?;
            let account = game
                .native()
                .account(locations.user)?
                .context("Missing fixture account")?;
            let slot = locations
                .user
                .join("save")
                .join(account_name(account))
                .join("slot_00");
            let (progress, caption) = match game {
                Game::Longshot => crate::triforce_save::tests::fixture(0),
                Game::Totk => crate::totk_save::tests::fixture(),
            };
            fs::write(slot.join("progress.sav"), &progress)?;
            fs::write(slot.join("caption.sav"), &caption)?;
            let mut later_caption = caption;
            later_caption[0x2c..0x30].copy_from_slice(&2027_u32.to_le_bytes());
            let mut cloud = Archive::parse(
                &read_blob(&locations.cloud_file)?.context("Missing fixture cloud save")?,
            )?;
            for entry in &mut cloud.entries {
                entry.mtime = 1;
                if entry.path == "save/slot_00/progress.sav" {
                    entry.data = Arc::from(progress.clone());
                } else if entry.path == "save/slot_00/caption.sav" {
                    entry.data = Arc::from(later_caption.clone());
                }
            }
            cloud.saved = 1;
            cloud.fingerprint = fingerprint(&cloud.entries)?.context("Missing cloud checksum")?;
            fs::write(&locations.cloud_file, cloud.encode()?)?;
            let expected = preview(&fixture.settings, "PC")?;
            assert_eq!(expected.decision, Decision::Conflict);
            let local = expected.local.as_ref().context("Missing local preview")?;
            let details = local.summary.slots[0]
                .details
                .as_ref()
                .context("Missing decoded NX save details")?;
            assert_eq!(details.max_hearts, Some(hearts));
            assert_eq!(details.rupees, Some(rupees));
            assert_eq!(details.play_seconds, Some(seconds));
            assert_eq!(details.saved_at.as_deref(), Some(date));
            let snapshot = game
                .native()
                .snapshot(locations.user)?
                .context("Missing native comparison save")?;
            assert_eq!(*local.summary, game.native().summary(&snapshot.bytes)?);
            assert!(local.summary.slots[5].details.is_none());
            assert!(local.summary.slots[5].details_error.is_some());
            let cloud = expected.cloud.as_ref().context("Missing cloud preview")?;
            assert!(cloud.saved_at.starts_with("1970-01-01"));
            assert!(
                cloud.summary.slots[0]
                    .details
                    .as_ref()
                    .and_then(|details| details.saved_at.as_deref())
                    .is_some_and(|date| date.starts_with("2027-"))
            );
            assert!(local.describe().contains("File/container timestamp:"));
            let mut tampered = expected.clone();
            tampered
                .local
                .as_mut()
                .context("Missing approval branch")?
                .summary
                .slots[0]
                .details
                .as_mut()
                .context("Missing approval details")?
                .play_seconds = Some(seconds + 1);
            let error = sync(&fixture.settings, &tampered, Direction::ToCloud, "PC")
                .err()
                .context("Changed comparison details were accepted")?;
            assert!(error.to_string().contains("changed since approval"));
            assert_eq!(fs::read(slot.join("progress.sav"))?, progress);
        }
        Ok(())
    }

    #[test]
    fn totk_round_trip_preserves_account_identity_other_accounts_and_full_journal_backup()
    -> Result<()> {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        let identity = TOTK_ACCOUNT.to_le_bytes();
        let account_dir = locations.user.join("save").join(account_name(identity));
        let other = locations
            .user
            .join("save")
            .join("00000000000000000000000000000002");
        seed(&other, 7)?;
        let journal = locations.user.join("save-tx");
        seed(&journal.join("ready-0000000010"), 4)?;
        seed(&journal.join("work"), 5)?;
        let expected = preview(&fixture.settings, "PC")?;
        assert_eq!(expected.decision, Decision::Conflict);
        let imported = sync(&fixture.settings, &expected, Direction::ToGame, "PC")?;
        assert_eq!(crate::totk::read_account(locations.user)?, Some(identity));
        assert_eq!(
            fs::read(account_dir.join("slot_05").join("progress.sav"))?,
            [9, 5, 1, 2]
        );
        assert_eq!(
            fs::read(other.join("slot_05").join("progress.sav"))?,
            [7, 5, 1, 2]
        );
        assert!(!journal.try_exists()?);
        let mut backup = ZipArchive::new(File::open(
            imported.backup.context("Missing import backup")?,
        )?)?;
        for (path, expected) in [
            ("before/totk-profile/account.uid".into(), identity.to_vec()),
            (
                format!(
                    "before/totk-profile/save/{}/slot_05/progress.sav",
                    account_name(identity)
                ),
                vec![1, 5, 1, 2],
            ),
            (
                "before/totk-profile/save-tx/ready-0000000010/slot_05/progress.sav".into(),
                vec![4, 5, 1, 2],
            ),
        ] {
            let mut actual = Vec::new();
            backup.by_name(&path)?.read_to_end(&mut actual)?;
            assert_eq!(actual, expected);
        }
        let mut settings = fixture.settings.clone();
        settings.base = Some(imported.base);
        assert_eq!(preview(&settings, "PC")?.decision, Decision::Matching);
        seed(&account_dir, 2)?;
        let changed = preview(&settings, "PC")?;
        assert_eq!(changed.decision, Decision::Send);
        let before = fs::read(&locations.cloud_file)?;
        let exported = sync(&settings, &changed, Direction::ToCloud, "PC")?;
        let cloud = Archive::parse(&fs::read(&locations.cloud_file)?)?;
        assert_eq!(cloud.game, Game::Totk);
        assert!(cloud.device.starts_with("Windows TotK Recomp"));
        assert_eq!(
            cloud
                .entries
                .iter()
                .find(|entry| entry.path == "save/slot_05/progress.sav")
                .context("Lost sixth slot")?
                .data
                .as_ref(),
            &[2, 5, 1, 2]
        );
        let mut backup = ZipArchive::new(File::open(
            exported.backup.context("Missing export backup")?,
        )?)?;
        let mut previous = Vec::new();
        backup
            .by_name("before/save.dmsync")?
            .read_to_end(&mut previous)?;
        assert_eq!(previous, before);
        Ok(())
    }

    #[test]
    fn totk_exports_numeric_ten_digit_ready_commits_not_uncommitted_data() -> Result<()> {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        let locations = fixture.settings.locations()?;
        let journal = locations.user.join("save-tx");
        for (name, marker) in [
            ("ready-0000000002", 2),
            ("ready-0000000010", 10),
            ("new", 99),
            ("work", 88),
        ] {
            seed(&journal.join(name), marker)?;
        }
        let expected = preview(&fixture.settings, "PC")?;
        sync(&fixture.settings, &expected, Direction::ToCloud, "PC")?;
        let cloud = Archive::parse(&fs::read(&locations.cloud_file)?)?;
        assert_eq!(
            cloud
                .entries
                .iter()
                .find(|entry| entry.path == "save/slot_00/progress.sav")
                .context("Missing latest save")?
                .data
                .as_ref(),
            &[10, 0, 1, 2]
        );
        seed(&journal.join("ready-4294967296"), 9)?;
        assert!(preview(&fixture.settings, "PC").is_err());
        Ok(())
    }

    #[test]
    fn totk_first_receive_creates_identity_but_never_guesses_an_existing_account() -> Result<()> {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        fs::remove_file(locations.user.join("account.uid"))?;
        assert!(preview(&fixture.settings, "PC").is_err());
        fs::remove_dir_all(
            locations
                .user
                .join("save")
                .join(account_name(TOTK_ACCOUNT.to_le_bytes())),
        )?;
        let expected = preview(&fixture.settings, "PC")?;
        assert!(expected.local.is_none());
        assert_eq!(expected.decision, Decision::Receive);
        sync(&fixture.settings, &expected, Direction::ToGame, "PC")?;
        let identity =
            crate::totk::read_account(locations.user)?.context("Identity was not created")?;
        assert!(identity.iter().any(|byte| *byte != 0));
        assert_eq!(
            fs::read(
                locations
                    .user
                    .join("save")
                    .join(account_name(identity))
                    .join("slot_05")
                    .join("progress.sav")
            )?,
            [9, 5, 1, 2]
        );
        assert_eq!(
            preview(&fixture.settings, "PC")?.decision,
            Decision::Matching
        );
        Ok(())
    }

    #[test]
    fn totk_stale_or_malformed_identity_and_other_game_containers_are_refused() -> Result<()> {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        let expected = preview(&fixture.settings, "PC")?;
        fs::write(locations.user.join("account.uid"), 2_u128.to_le_bytes())?;
        assert!(sync(&fixture.settings, &expected, Direction::ToGame, "PC").is_err());
        assert!(fs::read_dir(locations.backups)?.next().is_none());
        fs::write(locations.user.join("account.uid"), [0; 16])?;
        assert!(preview(&fixture.settings, "PC").is_err());
        fs::write(
            locations.user.join("account.uid"),
            TOTK_ACCOUNT.to_le_bytes(),
        )?;
        let longshot = Fixture::new(3)?;
        longshot.cloud(4)?;
        fs::write(
            &locations.cloud_file,
            fs::read(longshot.settings.locations()?.cloud_file)?,
        )?;
        assert!(preview(&fixture.settings, "PC").is_err());
        assert_eq!(
            fs::read(
                locations
                    .user
                    .join("save")
                    .join(account_name(TOTK_ACCOUNT.to_le_bytes()))
                    .join("slot_00")
                    .join("progress.sav")
            )?,
            [1, 0, 1, 2]
        );
        Ok(())
    }

    #[test]
    fn totk_identity_creation_race_rolls_back_without_overwriting_the_new_identity() -> Result<()> {
        let fixture = Fixture::for_game(Game::Totk, 1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        fs::remove_file(locations.user.join("account.uid"))?;
        fs::remove_dir_all(
            locations
                .user
                .join("save")
                .join(account_name(TOTK_ACCOUNT.to_le_bytes())),
        )?;
        let profile = Profile::read(locations.user, Game::Totk)?;
        let incoming = Archive::parse(&fs::read(&locations.cloud_file)?)?;
        let foreign = 7_u128.to_le_bytes();
        let result = install(&locations, &profile, &incoming, || {
            fs::write(locations.user.join("account.uid"), foreign)?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(crate::totk::read_account(locations.user)?, Some(foreign));
        assert!(fs::read_dir(locations.user.join("save"))?.next().is_none());
        Ok(())
    }

    #[test]
    fn codec_matches_native_record_checksum_order_and_ignores_timestamps() -> Result<()> {
        let entries = vec![
            Entry {
                kind: 1,
                path: "save/a".into(),
                data: Arc::from([]),
                mtime: 1_700_000_000,
            },
            Entry {
                kind: 2,
                path: "save/a/z".into(),
                data: Arc::from(b"inside".as_slice()),
                mtime: 1_700_000_000,
            },
            Entry {
                kind: 2,
                path: "save/a.txt".into(),
                data: Arc::from(b"outside".as_slice()),
                mtime: 1_700_000_000,
            },
        ];
        let mut digest = Sha256::new();
        for entry in &entries {
            let mut native = vec![entry.kind, 0];
            native.extend_from_slice(&(entry.path.len() as u16).to_le_bytes());
            native.extend_from_slice(&[0; 4]);
            native.extend_from_slice(&(entry.data.len() as u64).to_le_bytes());
            native.extend_from_slice(entry.path.as_bytes());
            native.extend_from_slice(&entry.data);
            digest.update(native);
        }
        let archive = Archive::build(entries.clone(), "fixture")?;
        let raw = archive.encode()?;
        let totk = Archive::build_for(Game::Totk, entries.clone(), "fixture")?;
        assert_eq!(totk.fingerprint, archive.fingerprint);
        assert_eq!(
            sha256(&totk.encode()?),
            "fa72021f4e2c6cabbe20c0d25b35968b008e5a3c10cd6b5348ae2388ec0ea016"
        );
        // Golden DMSYNC v1 output from the supplied transfer tool.
        assert_eq!(archive.fingerprint, "4d986f0c0c3a0123c596cb326bfad520");
        assert_eq!(
            sha256(&raw),
            "7724db1857381182327f0b632c95aa5e4261b41d0db8f7fa1b45d12176932026"
        );
        assert_eq!(
            &raw[16..48],
            &hex::encode(digest.finalize()).as_bytes()[..32]
        );
        assert_eq!(Archive::parse(&raw)?.entries, entries);
        assert_eq!(Archive::parse(&raw)?.encode()?, raw);
        let mut changed = entries.clone();
        for entry in &mut changed {
            entry.mtime += 500;
        }
        assert_eq!(
            Archive::build(changed, "other device")?.fingerprint,
            archive.fingerprint
        );
        let mut flat_order = entries;
        flat_order.sort_by(|left, right| left.path.cmp(&right.path));
        assert!(Archive::build(flat_order, "fixture").is_err());
        Ok(())
    }

    #[test]
    fn codec_rejects_corruption_unsafe_paths_attributes_and_size_limits() -> Result<()> {
        let entry = Entry {
            kind: 2,
            path: "save/file".into(),
            data: Arc::from(b"progress".as_slice()),
            mtime: 1,
        };
        let raw = Archive::build(vec![entry.clone()], "fixture")?.encode()?;
        for change in [0, 12, 56, HEADER_SIZE + 1, HEADER_SIZE + 4, raw.len() - 9] {
            let mut bad = raw.clone();
            bad[change] ^= 1;
            assert!(
                Archive::parse(&bad).is_err(),
                "Accepted corrupt byte {change}"
            );
        }
        assert!(Archive::parse(&raw[..raw.len() - 1]).is_err());
        let mut trailing = raw.clone();
        trailing.push(0);
        assert!(Archive::parse(&trailing).is_err());
        for path in [
            "save/../evil",
            "save//evil",
            "save/CON.txt",
            "save/a:b",
            "save/a\\b",
            "save/end.",
            "save_device/file",
            "save/.DS_Store",
            "save/missing/child",
        ] {
            assert!(
                Archive::build(
                    vec![Entry {
                        path: path.into(),
                        ..entry.clone()
                    }],
                    "fixture"
                )
                .is_err(),
                "Accepted {path}"
            );
        }
        assert!(
            Archive::build(
                vec![
                    entry.clone(),
                    Entry {
                        path: "save/FILE".into(),
                        ..entry
                    }
                ],
                "fixture"
            )
            .is_err()
        );
        let mut too_many = raw.clone();
        too_many[12..16].copy_from_slice(&10_001_u32.to_le_bytes());
        assert!(
            format!(
                "{:#}",
                Archive::parse(&too_many)
                    .err()
                    .context("Accepted excessive entries")?
            )
            .contains("10,000")
        );
        let maximum = (0..MAX_ENTRIES)
            .map(|number| Entry {
                kind: 2,
                path: format!("save/file-{number:05}"),
                data: Arc::from(b"x".as_slice()),
                mtime: 1,
            })
            .collect();
        assert_eq!(
            Archive::parse(&Archive::build(maximum, "fixture")?.encode()?)?
                .entries
                .len(),
            MAX_ENTRIES
        );
        let mut at_limit = raw.clone();
        at_limit[HEADER_SIZE + 8..HEADER_SIZE + 16]
            .copy_from_slice(&(MAX_PAYLOAD as u64).to_le_bytes());
        assert!(
            format!(
                "{:#}",
                Archive::parse(&at_limit)
                    .err()
                    .context("Accepted missing payload")?
            )
            .contains("Truncated")
        );
        let mut too_large = raw;
        too_large[HEADER_SIZE + 8..HEADER_SIZE + 16]
            .copy_from_slice(&(MAX_PAYLOAD as u64 + 1).to_le_bytes());
        assert!(
            format!(
                "{:#}",
                Archive::parse(&too_large)
                    .err()
                    .context("Accepted excessive payload")?
            )
            .contains("512 MiB")
        );
        Ok(())
    }

    #[test]
    fn corrupt_recognized_game_metadata_is_refused_before_replacing_progress() -> Result<()> {
        for game in [Game::Longshot, Game::Totk] {
            let fixture = Fixture::for_game(game, 1)?;
            fixture.cloud(9)?;
            let locations = fixture.settings.locations()?;
            let mut archive = Archive::parse(&fs::read(&locations.cloud_file)?)?;
            let (progress, caption) = match game {
                Game::Longshot => crate::triforce_save::tests::fixture(0),
                Game::Totk => crate::totk_save::tests::fixture(),
            };
            for entry in &mut archive.entries {
                if entry.path == "save/slot_00/progress.sav" {
                    entry.data = Arc::from(progress.clone());
                } else if entry.path == "save/slot_00/caption.sav" {
                    entry.data = Arc::from(caption.clone());
                }
            }
            archive.fingerprint =
                fingerprint(&archive.entries)?.context("Missing fixture checksum")?;
            let mut raw = archive.encode()?;
            let mut offset = HEADER_SIZE;
            for entry in &mut archive.entries {
                let start = offset + 24 + entry.path.len();
                if entry.path == "save/slot_00/progress.sav" {
                    let mut corrupt = entry.data.to_vec();
                    let field = if game == Game::Totk { 0x2c } else { 8 };
                    corrupt[field..field + 4].fill(0);
                    raw[start..start + corrupt.len()].copy_from_slice(&corrupt);
                    entry.data = Arc::from(corrupt);
                }
                offset = start + entry.data.len();
            }
            raw[16..48].copy_from_slice(
                fingerprint(&archive.entries)?
                    .context("Missing corrupt-fixture checksum")?
                    .as_bytes(),
            );
            fs::write(&locations.cloud_file, &raw)?;
            let error = preview(&fixture.settings, "PC")
                .err()
                .context("Accepted corrupt recognized metadata")?;
            assert!(format!("{error:#}").contains("metadata verification failed"));
            assert_eq!(
                fs::read(
                    locations
                        .user
                        .join("save")
                        .join(account_name(
                            locations
                                .kind
                                .native()
                                .account(locations.user)?
                                .context("Missing test identity")?
                        ))
                        .join("slot_00")
                        .join("progress.sav")
                )?,
                [1, 0, 1, 2]
            );
            assert!(fs::read_dir(locations.backups)?.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn interrupted_import_data_is_preserved_and_blocks_further_sync() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let locations = fixture.settings.locations()?;
        let recovery = locations.user.join(".nx2apple-recovery-fixture");
        fs::create_dir(&recovery)?;
        fs::write(recovery.join("retained-save"), b"recovery bytes")?;
        let state = Status::new(&fixture.settings);
        assert!(state.recovery_pending);
        assert!(state.message.contains(&recovery.display().to_string()));
        assert!(preview(&fixture.settings, "PC").is_err());
        assert_eq!(fs::read(recovery.join("retained-save"))?, b"recovery bytes");
        assert!(fs::read_dir(locations.backups)?.next().is_none());
        fs::remove_file(recovery.join("retained-save"))?;
        fs::remove_dir(recovery)?;
        assert!(!Status::new(&fixture.settings).recovery_pending);
        assert!(preview(&fixture.settings, "PC").is_ok());
        Ok(())
    }

    #[test]
    fn export_uses_highest_numeric_finished_commit_not_work_or_new() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let locations = fixture.settings.locations()?;
        let journal = locations.user.join("save-tx").join(account());
        for (name, marker) in [("ready-2", 2), ("ready-10", 10), ("new", 99), ("work", 88)] {
            seed(&journal.join(name), marker)?;
        }
        let expected = preview(&fixture.settings, "PC")?;
        assert_eq!(expected.decision, Decision::Send);
        assert_eq!(
            expected
                .local
                .as_ref()
                .context("Missing local preview")?
                .slots,
            6
        );
        let result = sync(&fixture.settings, &expected, Direction::ToCloud, "PC")?;
        let cloud = Archive::parse(&fs::read(&locations.cloud_file)?)?;
        assert_eq!(
            cloud
                .entries
                .iter()
                .find(|entry| entry.path == "save/slot_05/progress.sav")
                .context("Lost sixth slot")?
                .data
                .as_ref(),
            &[10, 5, 1, 2]
        );
        assert!(cloud.device.starts_with("Windows Longshot"));
        assert_eq!(
            fs::read(
                locations
                    .user
                    .join("save")
                    .join(account())
                    .join("slot_05")
                    .join("progress.sav")
            )?,
            [1, 5, 1, 2]
        );
        assert!(journal.join("new").is_dir());
        assert!(
            result
                .backup
                .context("Missing verified backup")?
                .with_extension("json")
                .is_file()
        );
        Ok(())
    }

    #[test]
    fn import_preserves_other_accounts_metadata_and_verified_save_and_journal_backups() -> Result<()>
    {
        let fixture = Fixture::new(1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        let account_path = locations.user.join("save").join(account());
        fs::write(account_path.join(".yuzu_save_size"), b"local metadata")?;
        let other = locations.user.join("save").join("other-account");
        seed(&other, 7)?;
        let journal = locations.user.join("save-tx").join(account());
        seed(&journal.join("ready-10"), 4)?;
        seed(&journal.join("work"), 5)?;
        fs::write(locations.user.join("settings.ini"), b"keep settings")?;
        let expected = preview(&fixture.settings, "PC")?;
        assert_eq!(expected.decision, Decision::Conflict);
        let outcome = sync(&fixture.settings, &expected, Direction::ToGame, "PC")?;
        assert_eq!(
            fs::read(account_path.join("slot_05").join("progress.sav"))?,
            [9, 5, 1, 2]
        );
        assert!(!journal.try_exists()?);
        assert_eq!(
            fs::read(other.join("slot_05").join("progress.sav"))?,
            [7, 5, 1, 2]
        );
        assert_eq!(
            fs::read(locations.user.join("settings.ini"))?,
            b"keep settings"
        );
        let backup = outcome.backup.context("Missing backup")?;
        let mut zip = ZipArchive::new(File::open(&backup)?)?;
        for (relative, expected) in [
            (
                format!(
                    "before/longshot-user/save/{}/slot_05/progress.sav",
                    account()
                ),
                vec![1, 5, 1, 2],
            ),
            (
                format!(
                    "before/longshot-user/save-tx/{}/ready-10/slot_05/progress.sav",
                    account()
                ),
                vec![4, 5, 1, 2],
            ),
            (
                format!("before/longshot-user/save/{}/.yuzu_save_size", account()),
                b"local metadata".to_vec(),
            ),
        ] {
            let mut actual = Vec::new();
            zip.by_name(&relative)?.read_to_end(&mut actual)?;
            assert_eq!(actual, expected);
        }
        let mut settings = fixture.settings.clone();
        settings.base = Some(outcome.base);
        assert_eq!(preview(&settings, "PC")?.decision, Decision::Matching);
        Ok(())
    }

    #[test]
    fn preview_and_matching_sync_do_not_create_save_backup_or_lock_files() -> Result<()> {
        let fixture = Fixture::new(1)?;
        let locations = fixture.settings.locations()?;
        let executable = locations.game.join("bin").join("longshot.exe");
        let before = fs::metadata(&executable)?.modified()?;
        let expected = preview(&fixture.settings, "PC")?;
        assert!(!locations.cloud_file.try_exists()?);
        assert!(fs::read_dir(locations.backups)?.next().is_none());
        let archive = Archive::build(
            Profile::read(locations.user, Game::Longshot)?
                .effective
                .native_entries(),
            "Apple",
        )?;
        fs::write(&locations.cloud_file, archive.encode()?)?;
        let matching = preview(&fixture.settings, "PC")?;
        assert_eq!(matching.decision, Decision::Matching);
        assert!(
            sync(&fixture.settings, &matching, Direction::ToCloud, "PC")?
                .backup
                .is_none()
        );
        assert!(fs::read_dir(locations.backups)?.next().is_none());
        assert_eq!(fs::metadata(executable)?.modified()?, before);
        assert!(sync(&fixture.settings, &expected, Direction::ToCloud, "PC").is_err());
        Ok(())
    }

    #[test]
    fn stale_cloud_journal_or_path_approval_never_replaces_progress() -> Result<()> {
        let fixture = Fixture::new(1)?;
        fixture.cloud(2)?;
        let expected = preview(&fixture.settings, "PC")?;
        fixture.cloud(3)?;
        assert!(sync(&fixture.settings, &expected, Direction::ToGame, "PC").is_err());
        let expected = preview(&fixture.settings, "PC")?;
        let locations = fixture.settings.locations()?;
        seed(
            &locations.user.join("save-tx").join(account()).join("work"),
            4,
        )?;
        assert!(sync(&fixture.settings, &expected, Direction::ToGame, "PC").is_err());
        assert!(fs::read_dir(locations.backups)?.next().is_none());
        let expected = preview(&fixture.settings, "PC")?;
        let mut changed = fixture.settings.clone();
        let another = fixture.temp.path().join("another-backup");
        fs::create_dir(&another)?;
        fs::copy(&locations.cloud_file, another.join("save.dmsync"))?;
        changed.set_cloud_dir(another)?;
        assert!(!changed.enabled && changed.base.is_none());
        changed.enabled = true;
        assert!(sync(&changed, &expected, Direction::ToGame, "PC").is_err());
        assert_eq!(
            fs::read(
                locations
                    .user
                    .join("save")
                    .join(account())
                    .join("slot_05")
                    .join("progress.sav")
            )?,
            [1, 5, 1, 2]
        );
        Ok(())
    }

    #[test]
    fn missing_save_uses_old_recovery_but_never_uncommitted_work_and_rejects_overlapping_locations()
    -> Result<()> {
        let fixture = Fixture::new(1)?;
        let locations = fixture.settings.locations()?;
        fs::remove_dir_all(locations.user.join("save").join(account()))?;
        let journal = locations.user.join("save-tx").join(account());
        seed(&journal.join("new"), 99)?;
        seed(&journal.join("work"), 88)?;
        assert!(preview(&fixture.settings, "PC")?.local.is_none());
        seed(&journal.join("old"), 7)?;
        let expected = preview(&fixture.settings, "PC")?;
        sync(&fixture.settings, &expected, Direction::ToCloud, "PC")?;
        let cloud = Archive::parse(&fs::read(&locations.cloud_file)?)?;
        assert_eq!(
            cloud
                .entries
                .iter()
                .find(|entry| entry.path == "save/account.sav")
                .context("Missing recovery save")?
                .data
                .as_ref(),
            &[7; 32]
        );
        seed(&journal.join("ready-1"), 1)?;
        seed(&journal.join("ready-01"), 2)?;
        assert!(preview(&fixture.settings, "PC").is_err());
        let mut overlapping = fixture.settings.clone();
        overlapping.backup_dir = overlapping.user_dir.clone();
        assert!(overlapping.validate_pairing().is_err());
        overlapping.enabled = false;
        assert!(preview(&overlapping, "PC").is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn failed_journal_quarantine_restores_the_original_save_and_retains_backup() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new(1)?;
        fixture.cloud(9)?;
        let locations = fixture.settings.locations()?;
        let journal = locations.user.join("save-tx").join(account());
        seed(&journal.join("work"), 4)?;
        let expected = preview(&fixture.settings, "PC")?;
        let _held = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(journal.join("work").join("account.sav"))?;
        assert!(sync(&fixture.settings, &expected, Direction::ToGame, "PC").is_err());
        assert_eq!(
            fs::read(
                locations
                    .user
                    .join("save")
                    .join(account())
                    .join("slot_05")
                    .join("progress.sav")
            )?,
            [1, 5, 1, 2]
        );
        assert_eq!(fs::read(journal.join("work").join("account.sav"))?, [4; 32]);
        let backups = fs::read_dir(locations.backups)?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(backups.len(), 1);
        assert_eq!(
            backups[0].path().extension(),
            Some(std::ffi::OsStr::new("zip"))
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn executable_protection_blocks_running_images_second_holders_and_new_launches() -> Result<()> {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let temp = tempfile::tempdir()?;
        let executable = temp.path().join("longshot.exe");
        let windows = std::env::var_os("SystemRoot").context("SystemRoot is unavailable")?;
        fs::copy(
            PathBuf::from(windows).join("System32").join("ping.exe"),
            &executable,
        )?;
        let mut command = Command::new(&executable);
        command
            .args(["-n", "3", "127.0.0.1"])
            .creation_flags(0x08000000)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn()?;
        let blocked = lock_game(Game::Longshot, temp.path()).is_err();
        child.wait()?;
        assert!(blocked, "A mapped executable was not protected");
        let handles = lock_game(Game::Longshot, temp.path())?;
        assert!(lock_game(Game::Longshot, temp.path()).is_err());
        assert!(
            command.spawn().is_err(),
            "Longshot could launch during replacement"
        );
        drop(handles);
        assert!(lock_game(Game::Longshot, temp.path()).is_ok());
        Ok(())
    }
}
