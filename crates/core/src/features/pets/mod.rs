use crate::host::fetch::{fetch_public, FetchError, FetchLimits};
use crate::scratch::ScratchDir;
use picture::Kind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
mod inflate;
mod picture;
#[cfg(test)]
mod tests;
mod zip;

pub const MAX_PET_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_NAME_CHARS: usize = 80;
const MAX_ID_BYTES: usize = 64;
const AGENTS_ROUTE: &str = "agents";
const MANIFEST: &str = "pet.json";
const INCOMING: &str = ".incoming";
const FALLBACK: &str = "horse";
const AGENT_DEFAULTS: [(&str, &str); 3] = [("antigravity", "drop"), ("claude", "clawd"), ("codex", "codex")];
const PET_SITE_PAGES: [&str; 3] = ["#/pets/", "share/", "pets/"];
const DOWNLOAD: FetchLimits = FetchLimits {
    bytes: MAX_PET_FILE_BYTES,
    time: Duration::from_secs(30),
    redirects: 5,
};

static BUILT_IN: LazyLock<Vec<Stored>> = LazyLock::new(|| {
    let pictures: [(&str, &str, &'static [u8]); 4] = [
        ("horse", "Horse", include_bytes!("../../../pets/horse.png")),
        ("sheepdog", "Sheepdog", include_bytes!("../../../pets/sheepdog.png")),
        ("drop", "Drop", include_bytes!("../../../pets/drop.png")),
        ("bunny", "Bunny", include_bytes!("../../../pets/bunny.png")),
    ];
    pictures
        .into_iter()
        .map(|(id, name, bytes)| Stored {
            id: id.into(),
            name: name.into(),
            rows: 9,
            kind: Kind::Png,
            bytes: Cow::Borrowed(bytes),
        })
        .collect()
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pet {
    pub id: String,
    pub name: String,
    pub rows: u32,
    pub sheet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PetList {
    pub pets: Vec<Pet>,
    pub agents: BTreeMap<String, String>,
    pub default: &'static str,
}

#[derive(Debug)]
pub struct PetSheet {
    pub bytes: Cow<'static, [u8]>,
    pub content_type: &'static str,
    pub version: String,
}

#[derive(Debug)]
pub enum PetSource {
    Link(String),
    Zip(Vec<u8>),
}

#[derive(Debug)]
pub enum PetError {
    Refused(String),
    Missing(String),
    Conflict(String),
    Download(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for PetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) | Self::Missing(why) | Self::Conflict(why) | Self::Download(why) => f.write_str(why),
            Self::Internal(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for PetError {}

impl From<anyhow::Error> for PetError {
    fn from(err: anyhow::Error) -> Self {
        Self::Internal(err)
    }
}

impl From<io::Error> for PetError {
    fn from(err: io::Error) -> Self {
        Self::Internal(err.into())
    }
}

impl From<FetchError> for PetError {
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::Refused(why) => Self::Refused(why),
            FetchError::Failed(why) => Self::Download(why),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default, skip_serializing)]
    name: Option<String>,
    #[serde(default)]
    spritesheet_path: Option<String>,
}

impl Manifest {
    fn read(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|e| format!("{MANIFEST} is not a pet description: {e}"))
    }

    fn shown_name(&self, id: &str) -> String {
        [&self.display_name, &self.name]
            .into_iter()
            .flatten()
            .map(|name| {
                let clean: String = name.chars().filter(|c| !c.is_control()).collect();
                clean.trim().chars().take(MAX_NAME_CHARS).collect::<String>()
            })
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| id.to_string())
    }
}

#[derive(Debug, Clone)]
struct Stored {
    id: String,
    name: String,
    rows: u32,
    kind: Kind,
    bytes: Cow<'static, [u8]>,
}

impl Stored {
    fn new(id: &str, manifest: &Manifest, kind: Kind, bytes: Vec<u8>) -> Result<Self, String> {
        Ok(Self {
            id: id.to_string(),
            name: manifest.shown_name(id),
            rows: picture::rows(&bytes, kind)?,
            kind,
            bytes: Cow::Owned(bytes),
        })
    }

    fn from_zip(zip: &[u8]) -> Result<Self, String> {
        let entries = zip::entries(zip, 2)?;
        let (manifests, others): (Vec<_>, Vec<_>) = entries.iter().partition(|e| e.name == MANIFEST);
        let ([manifest], [picture]) = (manifests.as_slice(), others.as_slice()) else {
            return Err(format!("the zip must hold {MANIFEST} and one picture"));
        };
        let kind = picture_kind(picture.name)?;
        let manifest = Manifest::read(&zip::unpack(zip, manifest, MAX_MANIFEST_BYTES)?)?;
        if manifest.spritesheet_path.as_deref().is_some_and(|p| p != picture.name) {
            return Err(format!("{MANIFEST} names a picture that is not in the zip"));
        }
        let id = manifest.id.as_deref().unwrap_or_default();
        if !is_pet_id(id) {
            return Err(id_rule(&format!("the id in {MANIFEST}")));
        }
        Self::new(id, &manifest, kind, zip::unpack(zip, picture, MAX_PET_FILE_BYTES)?)
    }

    fn from_folder(folder: &Path, id: &str) -> Result<Self, String> {
        let manifest = Manifest::read(&read_plain(&folder.join(MANIFEST), MAX_MANIFEST_BYTES)?)?;
        let picture = match &manifest.spritesheet_path {
            Some(name) => name.clone(),
            None => only_picture(folder)?,
        };
        let kind = picture_kind(&picture)?;
        Self::new(
            id,
            &manifest,
            kind,
            read_plain(&folder.join(&picture), MAX_PET_FILE_BYTES)?,
        )
    }

    fn write_to(&self, folder: &Path) -> Result<(), PetError> {
        let manifest = Manifest {
            id: Some(self.id.clone()),
            display_name: Some(self.name.clone()),
            name: None,
            spritesheet_path: Some(self.kind.file_name().into()),
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(anyhow::Error::from)?;
        for (name, bytes) in [(MANIFEST, json.as_slice()), (self.kind.file_name(), &self.bytes)] {
            let mut file = File::create_new(folder.join(name))?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Ok(())
    }

    fn version(&self) -> String {
        Sha256::digest(&self.bytes)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn listed(&self) -> Pet {
        Pet {
            id: self.id.clone(),
            name: self.name.clone(),
            rows: self.rows,
            sheet: format!("/api/v1/pets/{}/sheet?v={}", self.id, self.version()),
        }
    }
}

fn is_pet_id(id: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_');
    (1..=MAX_ID_BYTES).contains(&id.len()) && id.bytes().all(allowed) && id != AGENTS_ROUTE
}

fn id_rule(what: &str) -> String {
    format!("{what} must be 1 to {MAX_ID_BYTES} of a-z, 0-9, - and _, and not `{AGENTS_ROUTE}`")
}

fn picture_kind(name: &str) -> Result<Kind, String> {
    let inside = !name.contains(['/', '\\', ':', '\0']) && !name.starts_with('.');
    Kind::of_name(name)
        .filter(|_| inside)
        .ok_or_else(|| format!("`{name}` is not a plain .png or .webp file name"))
}

fn read_plain(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let shown = path.file_name().unwrap_or_default().to_string_lossy();
    let is_file = fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if !is_file {
        return Err(format!("{shown} is missing or not a plain file"));
    }
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit).read_to_end(&mut bytes))
        .map_err(|e| format!("reading {shown}: {e}"))?;
    if bytes.len() > max {
        return Err(format!("{shown} is larger than {max} bytes"));
    }
    Ok(bytes)
}

fn only_picture(folder: &Path) -> Result<String, String> {
    let names = fs::read_dir(folder).map_err(|e| format!("reading the folder: {e}"))?;
    let mut pictures = names
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| picture_kind(name).is_ok());
    match (pictures.next(), pictures.next()) {
        (Some(name), None) => Ok(name),
        _ => Err(format!(
            "{MANIFEST} names no picture, and the folder does not hold exactly one"
        )),
    }
}

fn built_in(id: &str) -> Option<&'static Stored> {
    BUILT_IN.iter().find(|pet| pet.id == id)
}

fn load(dir: &Path, id: &str) -> Result<Stored, String> {
    if !is_pet_id(id) {
        return Err(id_rule("the folder name"));
    }
    if built_in(id).is_some() {
        return Err("a built-in pet has this name".into());
    }
    let folder = dir.join(id);
    if !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
        return Err("it is not a folder".into());
    }
    Stored::from_folder(&folder, id)
}

fn scan(dir: &Path) -> Vec<(String, Result<Stored, String>)> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let pet = load(dir, &name);
            (name, pet)
        })
        .collect()
}

pub(crate) fn broken_pets(dir: &Path) -> Vec<(String, String)> {
    scan(dir)
        .into_iter()
        .filter_map(|(name, pet)| pet.err().map(|why| (name, why)))
        .collect()
}

pub(crate) fn pets_dir(state_db: &Path) -> PathBuf {
    state_db.with_file_name("pets")
}

pub(crate) fn agent_name(agent: &str) -> Result<String, PetError> {
    let lower = agent.trim().to_ascii_lowercase();
    let name = lower.strip_suffix("-acp").unwrap_or(&lower);
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    if (1..=MAX_ID_BYTES).contains(&name.len()) && name.bytes().all(allowed) {
        return Ok(name.to_string());
    }
    Err(PetError::Refused(format!("`{agent}` is not an agent name")))
}

fn pet_site_download(link: &str) -> Option<String> {
    let after = |text: &str, prefix: &str| {
        let (head, rest) = text.split_at_checked(prefix.len())?;
        head.eq_ignore_ascii_case(prefix).then(|| rest.to_string())
    };
    let rest = after(link, "https://").or_else(|| after(link, "http://"))?;
    let rest = after(&rest, "www.").unwrap_or(rest);
    let page = after(&rest, "codex-pets.net/")?;
    let id = PET_SITE_PAGES.iter().find_map(|prefix| page.strip_prefix(prefix))?;
    let id = id.split(['?', '#', '/']).next()?;
    is_pet_id(id).then(|| format!("https://codex-pets.net/api/pets/{id}/download"))
}

pub(crate) type Fetch = Arc<dyn Fn(&str) -> Result<Vec<u8>, FetchError> + Send + Sync>;

pub(crate) struct Shelf {
    dir: Option<PathBuf>,
    changing: Mutex<()>,
    fetch: Fetch,
}

impl Shelf {
    pub(crate) fn new(state_db: Option<&Path>) -> Self {
        Self {
            dir: state_db.map(pets_dir),
            changing: Mutex::new(()),
            fetch: Arc::new(|link| fetch_public(link, DOWNLOAD)),
        }
    }

    #[cfg(test)]
    pub(crate) fn fetch_with(&mut self, fetch: Fetch) {
        self.fetch = fetch;
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, ()> {
        self.changing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn folder(&self) -> Result<&Path, PetError> {
        self.dir
            .as_deref()
            .ok_or_else(|| PetError::Internal(anyhow::anyhow!("this drover has no state directory for pets")))
    }

    fn find(&self, id: &str) -> Result<Cow<'static, Stored>, PetError> {
        if let Some(pet) = built_in(id) {
            return Ok(Cow::Borrowed(pet));
        }
        let missing = || PetError::Missing(format!("no pet `{id}`"));
        let dir = self.dir.as_deref().filter(|_| is_pet_id(id)).ok_or_else(missing)?;
        load(dir, id).map(Cow::Owned).map_err(|_| missing())
    }

    pub(crate) fn has(&self, id: &str) -> Result<(), PetError> {
        self.find(id).map(drop)
    }

    pub(crate) fn list(&self, choices: BTreeMap<String, String>) -> PetList {
        let added = self.dir.as_deref().map_or_default(scan);
        let pets: Vec<Pet> = BUILT_IN
            .iter()
            .map(Stored::listed)
            .chain(
                added
                    .iter()
                    .filter_map(|(_, pet)| pet.as_ref().ok())
                    .map(Stored::listed),
            )
            .collect();
        let installed = |id: &str| pets.iter().any(|pet| pet.id == id);
        let mut agents: BTreeMap<String, String> = AGENT_DEFAULTS
            .into_iter()
            .map(|(agent, pet)| (agent.into(), if installed(pet) { pet } else { FALLBACK }.into()))
            .collect();
        agents.extend(choices.into_iter().filter(|(_, pet)| installed(pet)));
        PetList {
            pets,
            agents,
            default: FALLBACK,
        }
    }

    pub(crate) fn sheet(&self, id: &str) -> Result<PetSheet, PetError> {
        let pet = self.find(id)?.into_owned();
        Ok(PetSheet {
            version: pet.version(),
            content_type: pet.kind.content_type(),
            bytes: pet.bytes,
        })
    }

    pub(crate) fn add(&self, source: PetSource) -> Result<Pet, PetError> {
        let dir = self.folder()?;
        let zip = match source {
            PetSource::Zip(bytes) => bytes,
            PetSource::Link(link) => {
                let link = link.trim();
                (self.fetch)(&pet_site_download(link).unwrap_or_else(|| link.to_string()))?
            }
        };
        if zip.len() > MAX_PET_FILE_BYTES {
            return Err(PetError::Refused(format!(
                "the zip is larger than {MAX_PET_FILE_BYTES} bytes"
            )));
        }
        let pet = Stored::from_zip(&zip).map_err(PetError::Refused)?;
        let _changing = self.lock();
        let home = dir.join(&pet.id);
        if built_in(&pet.id).is_some() || fs::symlink_metadata(&home).is_ok() {
            let id = &pet.id;
            return Err(PetError::Conflict(format!("there is already a pet `{id}`")));
        }
        with_incoming(dir, |incoming| {
            pet.write_to(incoming)?;
            Ok(fs::rename(incoming, &home)?)
        })?;
        Ok(pet.listed())
    }

    pub(crate) fn remove(&self, id: &str, forget: impl FnOnce() -> anyhow::Result<()>) -> Result<(), PetError> {
        if built_in(id).is_some() {
            return Err(PetError::Conflict(format!("`{id}` is built in and cannot be removed")));
        }
        let home = self.folder()?.join(id);
        if !is_pet_id(id) || !fs::symlink_metadata(&home).is_ok_and(|m| m.is_dir()) {
            return Err(PetError::Missing(format!("no pet `{id}`")));
        }
        with_incoming(self.folder()?, |incoming| {
            fs::rename(&home, incoming.join(id))?;
            forget().map_err(|err| match fs::rename(incoming.join(id), &home) {
                Ok(()) => PetError::Internal(err),
                Err(e) => PetError::Internal(err.context(format!("putting the pet back: {e}"))),
            })
        })
    }
}

fn with_incoming<T>(dir: &Path, work: impl FnOnce(&Path) -> Result<T, PetError>) -> Result<T, PetError> {
    let incoming = dir.join(INCOMING);
    if fs::symlink_metadata(&incoming).is_ok() {
        fs::remove_dir_all(&incoming)?;
    }
    fs::create_dir_all(&incoming)?;
    let outcome = ScratchDir::in_dir(&incoming, "pet")
        .map_err(PetError::from)
        .and_then(|scratch| work(&scratch));
    drop(fs::remove_dir_all(&incoming));
    outcome
}
