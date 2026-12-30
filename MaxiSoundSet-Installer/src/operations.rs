use crate::platform;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
pub const APP: &[u8] = include_bytes!(env!("MAXI_APP_PAYLOAD"));
pub const VERSION: &str = env!("MAXI_APP_VERSION");
const MAGIC: &str = "MAXI-SOUNDSET-INSTALL-v1";
const MARKER: &str = ".maxi-install.json";
const UNINSTALLER: &str = "Uninstall.exe";
const UNINSTALLER_BACKUP: &str = "old-Uninstall.exe";
const FILES: [&str; 7] = [
    "MaxiSoundSet.exe",
    UNINSTALLER,
    "EULA_FA.md",
    "EULA_EN.md",
    "LICENSE.txt",
    "THIRD-PARTY-NOTICES.md",
    "ThirdParty-Licenses.txt",
];
#[derive(Serialize, Deserialize, Clone)]
pub struct Manifest {
    identity: String,
    root: PathBuf,
    version: String,
    files: Vec<String>,
    pub desktop: bool,
    pub startup: bool,
    integrated: bool,
    sha256: String,
}
#[derive(Clone)]
pub struct Options {
    pub accepted: bool,
    pub desktop: bool,
    pub startup: bool,
    pub integrated: bool,
    pub english: bool,
}
pub fn local_canonical(path: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(
        fs::canonicalize(path)?
            .to_string_lossy()
            .trim_start_matches("\\\\?\\")
            .to_owned(),
    ))
}
pub fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
pub fn no_links(path: &Path) -> Result<()> {
    for p in path.ancestors() {
        if let Ok(m) = fs::symlink_metadata(p) {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                !m.is_symlink() && m.file_attributes() & 0x400 == 0,
                "Symbolic links/junctions are not accepted: {}",
                p.display()
            )
        }
    }
    Ok(())
}
fn validate_data_directory(root: &Path) -> Result<()> {
    let path=root.join("Data");no_links(&path)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata)=>{use std::os::windows::fs::MetadataExt;ensure!(metadata.is_dir() && !metadata.is_symlink() && metadata.file_attributes()&0x400==0,"Data must be a regular directory without links");}
        Err(error) if error.kind()==std::io::ErrorKind::NotFound=>(),
        Err(error)=>return Err(error).context("Data directory could not be verified"),
    }
    Ok(())
}
pub fn safe_root(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "Choose an absolute installation path");
    ensure!(
        !path
            .components()
            .any(|p| matches!(p, Component::ParentDir | Component::CurDir)),
        "Relative path components are not accepted"
    );
    let s = path.to_string_lossy();
    ensure!(
        !s.contains('"') && !s.contains(['\r', '\n']) && !s.starts_with("\\\\"),
        "Choose a local drive path without quotes"
    );
    ensure!(
        s.encode_utf16().count() < 220,
        "Installation path is too long"
    );
    ensure!(
        path.file_name().is_some() && path.components().count() >= 3,
        "Do not install at a drive root"
    );
    no_links(path)?;
    for n in [
        "USERPROFILE",
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(v) = std::env::var_os(n) {
            let p = PathBuf::from(v);
            ensure!(
                !platform::same(path, &p),
                "Choose a dedicated application folder"
            );
            if n == "WINDIR" {
                ensure!(
                    !path.starts_with(&p),
                    "Do not install in Windows system folders"
                )
            }
        }
    }
    Ok(path.to_path_buf())
}
pub fn manifest(root: &Path) -> Result<Manifest> {
    no_links(root)?;
    no_links(&root.join(MARKER))?;
    let m: Manifest = serde_json::from_slice(
        &fs::read(root.join(MARKER))
            .context("This folder is not a registered MAXI SOUNDSET installation")?,
    )?;
    ensure!(
        m.identity == MAGIC
            && platform::same(root, &m.root)
            && m.files == FILES.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "Invalid installation ownership record"
    );
    Ok(m)
}
pub fn install_target_running(request: &Path) -> Result<bool> {
    let root = safe_root(request)?;
    if !root.join(MARKER).try_exists()? {
        return Ok(false);
    }
    manifest(&root)?;
    validate_data_directory(&root)?;
    validate_integrated_target(&root)?;
    crate::running_app::is_running(&root)
}

fn validate_integrated_target(root: &Path) -> Result<()> {
    if let Some(path) = platform::text(platform::UNINSTALL_KEY, "InstallLocation")? {
        ensure!(
            platform::same(Path::new(&path), root),
            "A different installation is already registered at {path}. Uninstall it before choosing another folder."
        );
    }
    Ok(())
}

#[derive(Debug)]
pub struct InstallAppRunning;

impl std::fmt::Display for InstallAppRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MAXI SOUNDSET is running at the selected installation location")
    }
}

impl std::error::Error for InstallAppRunning {}

fn check_install_target(root: &Path, integrated: bool) -> Result<Option<LegacyUninstaller>> {
    use crate::cable_evidence::{recovery, Recovery};
    validate_data_directory(root)?;
    if integrated {
        validate_integrated_target(root)?;
    }
    let mut installed = None;
    if root.try_exists()? {
        ensure!(root.is_dir(), "Install location is not a folder");
        for entry in fs::read_dir(root)? {
            ensure!(
                !entry?.file_name().to_string_lossy().starts_with(".maxi-update-"),
                "An earlier update has retained backups. Resolve it before installing again."
            );
        }
        if root.join(MARKER).try_exists()? {
            installed = Some(manifest(root)?);
            ensure!(!crate::running_app::is_running(root)?, InstallAppRunning);
        } else {
            for name in FILES {
                ensure!(
                    !root.join(name).try_exists()?,
                    "Existing files are not owned by the installer: {}",
                    root.join(name).display()
                );
            }
        }
    }
    match recovery(&root.join("Data")) {
        Recovery::Clear => (),
        Recovery::Pending => {
            // Only the standalone upgrade of a stopped, owned installation
            // may carry recovery forward. This path never writes the marker.
            let installed = installed.as_ref().context("Pending audio recovery requires an existing MAXI SOUNDSET installation")?;
            ensure!(
                crate::update_handoff::version(VERSION)? > crate::update_handoff::version(&installed.version)?,
                "Install a newer version to keep the pending audio recovery"
            );
            let executable = root.join("MaxiSoundSet.exe");
            no_links(&executable)?;
            let digest = format!("{:x}", Sha256::digest(fs::read(executable)?));
            ensure!(digest.eq_ignore_ascii_case(&installed.sha256), "The current app does not match this installation's ownership record");
        }
        Recovery::Invalid | Recovery::Unknown => bail!("Audio recovery data could not be verified. The installation was kept."),
    }
    match installed.as_ref() {
        Some(installed) => LegacyUninstaller::identify(root, installed),
        None => Ok(None),
    }
}

#[derive(Clone, Copy)]
struct LegacyUninstaller {
    setup_size: u64,
    setup_sha256: &'static str,
    original_attributes: u32,
}

impl LegacyUninstaller {
    fn identify(root: &Path, installed: &Manifest) -> Result<Option<Self>> {
        use std::os::windows::fs::MetadataExt;

        // These are the exact Setup images and embedded app payloads known to
        // have used the old copy operation, including the private 1.0.5 rc.1.
        let (app_size, app_sha256, setup_size, setup_sha256) = match installed.version.as_str() {
            "1.0.3" => (
                23_885_824, "c71f3d2573ad848dca778e38479293e39b15f5e294401ef255dfb8609b8da5e5",
                43_865_600, "b3b569033751dd7aa6363defbaee7e2ca2fa608216357271274a1f54f0f8dd30",
            ),
            "1.0.4" => (
                21_486_080, "9e4f8acfe9e0aafd08d30335b62b31176a69c6fe4c9efc103a0f8ecbff483401",
                39_535_616, "0101ff3f97ecec7190067ec09e74e1f17668fa00e27cbc52d4a8b9d772365a37",
            ),
            "1.0.5" => (
                22_617_088, "1f3a62e399e8af68652905d1cc8607751a62f34e4541228230a046101d5a03bf",
                40_677_376, "f7cb8d6f4a9a8f6a5dfb46e84c6343905c9d509ff196db2f0ade488d8e0ec3b6",
            ),
            _ => return Ok(None),
        };
        let path = root.join(UNINSTALLER);
        no_links(&path)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !metadata.permissions().readonly()
            || metadata.len() != setup_size
            || !installed.sha256.eq_ignore_ascii_case(app_sha256)
            || crate::update_handoff::verify_file(&root.join("MaxiSoundSet.exe"), app_size, app_sha256).is_err()
        {
            return Ok(None);
        }
        let legacy = Self { setup_size, setup_sha256, original_attributes: metadata.file_attributes() };
        Ok(legacy.open_readonly(&path)?.map(|_| legacy))
    }

    fn open_readonly(self, path: &Path) -> Result<Option<File>> {
        use std::{io::Read, os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle}};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
                FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES,
            },
        };

        no_links(path)?;
        let mut file = OpenOptions::new()
            .access_mode((FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES | DELETE).0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .with_context(|| format!("Checking legacy uninstaller {}", path.display()))?;
        let metadata = file.metadata()?;
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut information)?; }
        if !metadata.is_file()
            || !metadata.permissions().readonly()
            || metadata.len() != self.setup_size
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || information.nNumberOfLinks != 1
        {
            return Ok(None);
        }
        let mut digest = Sha256::new();
        io::copy(&mut (&mut file).take(self.setup_size + 1), &mut digest)?;
        Ok((format!("{:x}", digest.finalize()) == self.setup_sha256).then_some(file))
    }

    fn discard_backup(self, stage: &Path) -> Result<()> {
        use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FileDispositionInfo, SetFileInformationByHandle, FILE_ATTRIBUTE_NORMAL,
                FILE_ATTRIBUTE_READONLY, FILE_DISPOSITION_INFO,
            },
        };

        let path = stage.join(UNINSTALLER_BACKUP);
        let file = self.open_readonly(&path)?.context("Legacy uninstaller backup no longer matches")?;
        let original = file.metadata()?.file_attributes();
        let writable = original & !FILE_ATTRIBUTE_READONLY.0;
        // The installed file retains its attributes until the transaction commits.
        // Change and delete this authenticated backup through the same file handle.
        // A zero attribute word tells Windows to leave the attributes unchanged.
        set_file_attributes(&file, if writable == 0 { FILE_ATTRIBUTE_NORMAL.0 } else { writable })?;
        let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
        let result = unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                std::ptr::from_ref(&delete).cast(),
                std::mem::size_of_val(&delete) as u32,
            )
        };
        if let Err(error) = result {
            if let Err(restore) = set_file_attributes(&file, original) {
                bail!("Could not discard {}: {error}; could not restore its permissions: {restore}", path.display());
            }
            return Err(error).with_context(|| format!("Discarding {}", path.display()));
        }
        Ok(())
    }

    fn restore_attributes(self, path: &Path) -> Result<()> {
        use std::os::windows::fs::MetadataExt;

        let file = self.open_readonly(path)?.context("Legacy uninstaller no longer matches")?;
        if file.metadata()?.file_attributes() != self.original_attributes {
            set_file_attributes(&file, self.original_attributes)?;
        }
        Ok(())
    }
}

fn set_file_attributes(file: &File, attributes: u32) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FileBasicInfo, SetFileInformationByHandle, FILE_BASIC_INFO},
    };

    let basic = FILE_BASIC_INFO { FileAttributes: attributes, ..Default::default() };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            std::ptr::from_ref(&basic).cast(),
            std::mem::size_of_val(&basic) as u32,
        )?;
    }
    Ok(())
}

fn writable(file: &Path) -> Result<()> {
    no_links(file)?;
    if file.exists() {
        OpenOptions::new().write(true).open(file).with_context(|| {
            format!(
                "Check for a file in use or missing write permission: {}",
                file.display()
            )
        })?;
    }
    Ok(())
}

pub(crate) fn copy_generated_executable(source: &Path, destination: &Path) -> Result<()> {
    // A setup on read-only media must produce a writable executable on disk.
    let mut source = File::open(source)?;
    let mut destination = OpenOptions::new().write(true).create_new(true).open(destination)?;
    io::copy(&mut source, &mut destination)?;
    destination.sync_all()?;
    Ok(())
}

fn payload() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("MaxiSoundSet.exe", APP),
        ("EULA_FA.md", include_bytes!("../assets/EULA_FA.md")),
        ("EULA_EN.md", include_bytes!("../assets/EULA_EN.md")),
        (
            "LICENSE.txt",
            include_bytes!("../../MaxiSoundSet-Rust/LICENSE.txt"),
        ),
        (
            "THIRD-PARTY-NOTICES.md",
            include_bytes!("../assets/THIRD-PARTY-NOTICES.md"),
        ),
        (
            "ThirdParty-Licenses.txt",
            include_bytes!("../assets/ThirdParty-Licenses.txt"),
        ),
    ]
}
pub fn install(
    request: &Path,
    setup: &Path,
    options: Options,
    mut progress: impl FnMut(f32),
) -> Result<PathBuf> {
    ensure!(options.accepted, "Accept the agreement before installation");
    ensure!(
        crate::update_handoff::payload_version(APP)? == VERSION,
        "Embedded application version does not match this installer. No installation files were changed."
    );
    let _root_lease = platform::acquire_root_lease(request)?;
    let root = safe_root(request)?;
    let legacy_uninstaller = check_install_target(&root, options.integrated)?;
    for n in FILES.into_iter().chain([MARKER]) {
        if n != UNINSTALLER || legacy_uninstaller.is_none() {
            writable(&root.join(n))?;
        }
    }
    let settings_path = root.join("Data/settings.json");
    no_links(&settings_path)?;
    let mut settings: serde_json::Value = if settings_path.try_exists()? {
        serde_json::from_slice(&fs::read(&settings_path)?)
            .context("Existing settings are invalid; preserve them and choose another folder")?
    } else {
        serde_json::json!({"english": options.english})
    };
    ensure!(
        settings.is_object(),
        "Existing settings must be a JSON object"
    );
    let write_settings = settings["startup"].as_bool() != Some(options.startup);
    if write_settings {
        writable(&settings_path)?;
        settings["startup"] = serde_json::json!(options.startup);
    }
    let _com = if options.integrated {
        Some(platform::Com::new()?)
    } else {
        None
    };
    let links = if options.integrated {
        platform::shortcut_paths(options.desktop)?
    } else {
        vec![]
    };
    platform::preflight_shortcuts(&links, &root)?;
    let snapshot = if options.integrated {
        Some(platform::Snapshot::capture()?)
    } else {
        None
    };
    let mut old_links = Vec::new();
    for (p, _) in &links {
        old_links.push((
            p.clone(),
            if p.exists() { Some(fs::read(p)?) } else { None },
        ))
    }
    fs::create_dir_all(&root)?;
    let root = local_canonical(&root)?;
    no_links(&root)?;
    let stage = root.join(format!(".maxi-stage-{}", nonce()));
    fs::create_dir(&stage)?;
    let mut backups: Vec<String> = Vec::new();
    let mut installed: Vec<String> = Vec::new();
    let mut old_settings_taken = false;
    let mut new_settings_installed = false;
    let mut integration_started = false;
    let mut legacy_backup = None;
    let result = (|| -> Result<()> {
        progress(0.04);
        if write_settings {
            fs::write(stage.join("new-settings.json"), serde_json::to_vec_pretty(&settings)?)?;
        }
        for (n, bytes) in payload() {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(stage.join(n))?;
            for (i, chunk) in bytes.chunks(1024 * 1024).enumerate() {
                f.write_all(chunk)?;
                if n == "MaxiSoundSet.exe" {
                    progress(
                        0.05 + 0.5 * ((i + 1) * 1024 * 1024).min(bytes.len()) as f32
                            / bytes.len() as f32,
                    )
                }
            }
            f.sync_all()?
        }
        copy_generated_executable(setup, &stage.join("Uninstall.exe"))
            .context("Staging Uninstall.exe")?;
        let m = Manifest {
            identity: MAGIC.into(),
            root: root.clone(),
            version: VERSION.into(),
            files: FILES.iter().map(|s| s.to_string()).collect(),
            desktop: options.desktop,
            startup: options.startup,
            integrated: options.integrated,
            sha256: format!("{:x}", Sha256::digest(APP)),
        };
        fs::write(stage.join(MARKER), serde_json::to_vec_pretty(&m)?)?;
        // The app can be reopened while the payload is being staged.
        let legacy_uninstaller = check_install_target(&root, options.integrated)?;
        if legacy_uninstaller.is_none() {
            writable(&root.join(UNINSTALLER))?;
        }
        for n in FILES.into_iter().chain([MARKER]) {
            let dst = root.join(n);
            if dst.exists() {
                let backup = stage.join(format!("old-{n}"));
                fs::rename(&dst, &backup)?;
                backups.push(n.into());
                if let Some(legacy) = legacy_uninstaller.filter(|_| n == UNINSTALLER) {
                    ensure!(legacy.open_readonly(&backup)?.is_some(), "Legacy Uninstall.exe changed during installation");
                    legacy_backup = Some(legacy);
                }
            }
            fs::rename(stage.join(n), dst)?;
            installed.push(n.into())
        }
        if write_settings {
            fs::create_dir_all(settings_path.parent().unwrap())?;
            if settings_path.exists() {
                fs::rename(&settings_path, stage.join("old-settings.json"))?;
                old_settings_taken = true;
            }
            fs::rename(stage.join("new-settings.json"), &settings_path)?;
            new_settings_installed = true;
        }
        progress(0.8);
        if options.integrated {
            integration_started = true;
            for (p, t) in &links {
                fs::create_dir_all(p.parent().unwrap())?;
                platform::shortcut(p, &root.join(t))?
            }
            platform::register(
                &root,
                VERSION,
                options.startup,
                ((APP.len() + fs::metadata(setup)?.len() as usize) / 1024) as u32,
            )?;
        }
        progress(1.0);
        Ok(())
    })();
    if let Err(error) = result {
        let mut failed = Vec::new();
        if new_settings_installed {
            if let Err(e) = fs::remove_file(&settings_path) {
                failed.push(e.to_string());
            }
        }
        if old_settings_taken {
            if let Err(e) = fs::rename(stage.join("old-settings.json"), &settings_path) {
                failed.push(e.to_string());
            }
        }
        if let Some(s) = snapshot.filter(|_| integration_started) {
            if let Err(e) = s.restore() {
                failed.push(e.to_string())
            }
        }
        for (p, data) in old_links.into_iter().filter(|_| integration_started) {
            let r = if let Some(d) = data {
                fs::write(&p, d)
            } else if p.exists() {
                fs::remove_file(&p)
            } else {
                Ok(())
            };
            if let Err(e) = r {
                failed.push(e.to_string())
            }
        }
        for n in installed.iter().rev() {
            if let Err(e) = fs::remove_file(root.join(n)) {
                failed.push(e.to_string())
            }
        }
        for n in &backups {
            let destination = root.join(n);
            let restoration = (|| -> Result<()> {
                fs::rename(stage.join(format!("old-{n}")), &destination)?;
                if let Some(legacy) = legacy_backup.filter(|_| n == UNINSTALLER) {
                    legacy.restore_attributes(&destination)?;
                }
                Ok(())
            })();
            if let Err(e) = restoration {
                failed.push(format!("Restoring {n}: {e:#}"));
            }
        }
        if failed.is_empty() {
            let _ = fs::remove_dir_all(&stage);
        } else {
            bail!(
                "{error:#}; rollback incomplete, backups kept at {}: {}",
                stage.display(),
                failed.join("; ")
            )
        }
        return Err(error);
    }
    no_links(&stage)?;
    if let Some(legacy) = legacy_backup {
        legacy.discard_backup(&stage)?;
    }
    fs::remove_dir_all(&stage)?;
    Ok(root)
}
/// A bounded upgrade owns only FILES/MARKER, never Data or Shell Links.
pub struct PendingUpgrade {
    pub root: PathBuf,
    pub stage: PathBuf,
    pub previous_version: String,
    metadata: platform::UpdateMetadataSnapshot,
    pending_restores: VecDeque<String>,
    legacy_backup: Option<LegacyUninstaller>,
}
impl PendingUpgrade {
    pub fn commit(self) -> Result<()> {
        remove_update_stage(&self.stage, self.legacy_backup).context("Update succeeded but its backup stage could not be removed")
    }
    pub fn rollback(&mut self) -> Result<()> {
        ensure!(!crate::running_app::is_running(&self.root)?, "The application is still running; update backups were kept");
        validate_data_directory(&self.root)?;
        ensure!(crate::cable_evidence::recovery(&self.root.join("Data")) == crate::cable_evidence::Recovery::Clear, "Audio recovery is not clear; update backups were kept");
        self.rollback_files()
    }
    fn rollback_files(&mut self) -> Result<()> {
        let restore = (|| -> Result<()> {
            no_links(&self.stage)?;
            no_links(&self.root)?;
            while let Some(name) = self.pending_restores.front() {
                if name != UNINSTALLER || self.legacy_backup.is_none() {
                    restore_update_backup(&self.stage, &self.root, name)
                        .with_context(|| format!("Restoring {name}"))?;
                }
                self.pending_restores.pop_front();
            }
            self.metadata.restore().context("Restoring installation metadata")?;
            if let Some(legacy) = self.legacy_backup {
                // Move the original last, retaining its attributes and any
                // other metadata, and keep it available until rollback succeeds.
                let backup = self.stage.join(UNINSTALLER_BACKUP);
                let destination = self.root.join(UNINSTALLER);
                if backup.try_exists()? {
                    replace_update_file(&backup, &destination).context("Restoring legacy Uninstall.exe")?;
                }
                // Some volumes set Archive on rename. Restore the exact
                // recorded attributes through the authenticated file handle.
                legacy.restore_attributes(&destination).context("Restoring legacy Uninstall.exe attributes")?;
                self.legacy_backup = None;
            }
            Ok(())
        })();
        restore.with_context(|| format!("Rollback incomplete; backups retained at {}", self.stage.display()))?;
        remove_update_stage(&self.stage, None).with_context(|| {
            format!("Installation restored; could not clean backup stage {}", self.stage.display())
        })
    }
}

fn restore_update_backup(stage: &Path, root: &Path, name: &str) -> Result<()> {
    let backup = stage.join(format!("old-{name}"));
    let temporary = stage.join(format!("restore-{name}"));
    let destination = root.join(name);
    for path in [&backup, &temporary, &destination] {
        crate::update_handoff::no_links(path)?;
    }
    fs::copy(&backup, &temporary)?;
    OpenOptions::new().write(true).open(&temporary)?.sync_all()?;
    // Keep the original in the stage until every file and the metadata restore.
    // A failed replacement leaves an existing destination intact.
    replace_update_file(&temporary, &destination)
}

fn replace_update_file(source: &Path, destination: &Path) -> Result<()> {
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH},
    };

    crate::update_handoff::no_links(source)?;
    crate::update_handoff::no_links(destination)?;
    unsafe {
        MoveFileExW(
            PCWSTR(platform::wide(source.as_os_str()).as_ptr()),
            PCWSTR(platform::wide(destination.as_os_str()).as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    Ok(())
}

fn check_update_targets(root: &Path, installed: &Manifest) -> Result<Option<LegacyUninstaller>> {
    let legacy_uninstaller = LegacyUninstaller::identify(root, installed)?;
    for name in FILES.into_iter().chain([MARKER]) {
        let path = root.join(name);
        no_links(&path)?;
        ensure!(
            !fs::metadata(path)?.permissions().readonly()
                || (name == UNINSTALLER && legacy_uninstaller.is_some()),
            "Owned installation file is read-only: {name}"
        );
    }
    Ok(legacy_uninstaller)
}

pub fn preflight_update(root: &Path, setup: &Path, target: &str) -> Result<()> {
    ensure!(target == VERSION && crate::update_handoff::payload_version(APP)? == target, "Embedded application version does not match this installer; no update files were changed");
    let root = safe_root(root)?; let m = manifest(&root)?; validate_data_directory(&root)?;
    ensure!(crate::update_handoff::version(target)? > crate::update_handoff::version(&m.version)?, "Update version must be newer than the installed version");
    ensure!(platform::text(platform::UNINSTALL_KEY,"InstallLocation")?.is_some_and(|p| platform::same(Path::new(&p), &root)), "Registered installation differs from update root");
    no_links(setup)?;
    for entry in fs::read_dir(&root)? { let entry = entry?; ensure!(!entry.file_name().to_string_lossy().starts_with(".maxi-update-"), "An earlier update has retained backups. Resolve that update before retrying."); }
    check_update_targets(&root, &m)?;
    // Probe dedicated-directory permissions without reading or writing Data.
    let probe = root.join(format!(".maxi-write-probe-{}",crate::update_handoff::token()?));
    let file = OpenOptions::new().write(true).create_new(true).open(&probe).context("Installation folder is not writable by this user. Update cannot request elevation.")?;
    drop(file); fs::remove_file(probe)?; Ok(())
}
fn remove_update_stage(stage: &Path, legacy_backup: Option<LegacyUninstaller>) -> Result<()> {
    no_links(stage)?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(stage)? {
        let entry = entry?; let path = entry.path(); no_links(&path)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let old_name = name.strip_prefix("old-");
        ensure!(entry.file_type()?.is_file() && (FILES.contains(&name.as_str()) || name == MARKER || old_name.is_some_and(|n| FILES.contains(&n) || n == MARKER) || ["transaction.json","health.json","health.writing"].contains(&name.as_str())), "Unexpected update stage member; retained for recovery: {}",path.display());
        if name != UNINSTALLER_BACKUP || legacy_backup.is_none() {
            paths.push(path);
        }
    }
    if let Some(legacy) = legacy_backup {
        legacy.discard_backup(stage)?;
    }
    for path in paths { fs::remove_file(path)?; }
    fs::remove_dir(stage)?; Ok(())
}
pub fn begin_update(root: &Path, setup: &Path, target: &str, token: &str) -> Result<PendingUpgrade> {
    preflight_update(root,setup,target)?;
    ensure!(!crate::running_app::is_running(root)?, "Close the application before replacing its files");
    ensure!(crate::cable_evidence::recovery(&root.join("Data")) == crate::cable_evidence::Recovery::Clear, "Restore audio before replacing application files");
    begin_update_payload(root, setup, target, token, payload())
}
fn begin_update_payload(root: &Path, setup: &Path, target: &str, token: &str, contents: Vec<(&str,&[u8])>) -> Result<PendingUpgrade> {
    ensure!(crate::update_handoff::valid_token(token), "Invalid update token");
    let root = local_canonical(root)?; let previous = manifest(&root)?;
    validate_data_directory(&root)?;
    let stage = root.join(format!(".maxi-update-{token}")); no_links(&stage)?; fs::create_dir(&stage).context("Creating upgrade stage")?;
    let mut transaction = PendingUpgrade { root: root.clone(), stage: stage.clone(), previous_version: previous.version.clone(), metadata: platform::UpdateMetadataSnapshot::capture()?, pending_restores: VecDeque::new(), legacy_backup: None };
    let result = (|| -> Result<()> {
        crate::update_handoff::write_json(&stage.join("transaction.json"), &serde_json::json!({"token":token,"root":root,"previous_version":previous.version,"target_version":target,"metadata":transaction.metadata.record(),"owned_files":FILES,"state":"staging"}))?;
        for (name,bytes) in &contents { ensure!(FILES.contains(name) && *name != "Uninstall.exe", "Unexpected update payload member"); let mut file = OpenOptions::new().write(true).create_new(true).open(stage.join(name)).with_context(||format!("Creating staged {name}"))?; file.write_all(bytes).with_context(||format!("Writing staged {name}"))?; file.sync_all().with_context(||format!("Flushing staged {name}"))?; }
        copy_generated_executable(setup, &stage.join("Uninstall.exe")).context("Staging update setup")?;
        let new_app = contents.iter().find(|(name,_)| *name == "MaxiSoundSet.exe").context("Missing update app")?.1;
        let legacy_uninstaller = check_update_targets(&root, &previous)?;
        let updated = Manifest { version: target.into(), sha256: format!("{:x}",Sha256::digest(new_app)), ..previous };
        crate::update_handoff::write_json(&stage.join(MARKER), &updated)?;
        for name in FILES.into_iter().chain([MARKER]) {
            no_links(&root.join(name))?; no_links(&stage.join(name))?;
            let backup = stage.join(format!("old-{name}"));
            fs::rename(root.join(name), &backup).with_context(||format!("Backing up {name}"))?;
            transaction.pending_restores.push_back(name.into());
            if let Some(legacy) = legacy_uninstaller.filter(|_| name == UNINSTALLER) {
                transaction.legacy_backup = Some(legacy);
                ensure!(legacy.open_readonly(&backup)?.is_some(), "Legacy Uninstall.exe changed during update");
            }
            fs::rename(stage.join(name),root.join(name)).with_context(||format!("Replacing {name}"))?;
        }
        platform::update_registration_metadata(&root,target,((new_app.len() as u64 + fs::metadata(setup)?.len()) / 1024).min(u32::MAX as u64) as u32).context("Updating emulated or HKCU metadata")?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Err(rollback) = transaction.rollback_files() { bail!("{error:#}; {rollback:#}"); }
        return Err(error);
    }
    Ok(transaction)
}

#[cfg(test)]
mod update_tests {
    use super::*;
    fn fixture() -> (PathBuf,PathBuf,PathBuf,platform::TestScope) {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).ancestors().find(|p|p.file_name().is_some_and(|s|s == "outputs")).map(Path::to_path_buf).unwrap_or_else(||std::env::temp_dir());
        let sandbox = workspace.join("verification").join(format!("mu-{}",crate::update_handoff::token().unwrap()));
        let root = sandbox.join("i"); fs::create_dir_all(root.join("Data")).unwrap();
        let scope = platform::TestScope::new(&sandbox,false).unwrap();
        for name in FILES { fs::write(root.join(name),format!("old fixture {name}")).unwrap(); }
        fs::write(root.join("Data/settings.json"),b"\xef\xbb\xbf{ personal arbitrary bytes }\r\n").unwrap();
        fs::write(root.join("Data/other.bin"),[0,1,2,255]).unwrap();
        let root = local_canonical(&root).unwrap();
        let m = Manifest { identity:MAGIC.into(),root:root.clone(),version:"1.0.2".into(),files:FILES.iter().map(|v|v.to_string()).collect(),desktop:true,startup:true,integrated:true,sha256:format!("{:x}",Sha256::digest(fs::read(root.join("MaxiSoundSet.exe")).unwrap())) };
        fs::write(root.join(MARKER),serde_json::to_vec(&m).unwrap()).unwrap();
        platform::register(&root,"1.0.2",true,42).unwrap(); platform::test_set_startup("unrelated startup bytes --keep").unwrap();
        let setup = sandbox.join("source-owned-setup-fixture"); fs::write(&setup,b"fixture setup source").unwrap();
        (sandbox,root,setup,scope)
    }
    fn contents() -> Vec<(&'static str,&'static [u8])> { FILES.into_iter().filter(|n|*n!="Uninstall.exe").map(|n|(n,b"new owned fixture".as_slice())).collect() }
    fn files(root:&Path) -> Vec<(String,Vec<u8>)> { FILES.into_iter().chain([MARKER,"Data/settings.json","Data/other.bin"]).map(|n|(n.into(),fs::read(root.join(n)).unwrap())).collect() }

    fn set_fixture_readonly(path: &Path, readonly: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(readonly);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn set_fixture_attributes(path: &Path, attributes: u32) {
        use windows::{core::PCWSTR, Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES}};

        unsafe {
            SetFileAttributesW(PCWSTR(platform::wide(path.as_os_str()).as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes)).unwrap();
        }
    }

    fn legacy_readonly_fixture(root: &Path, version: &'static str) {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap();
        let uninstaller = root.join("Uninstall.exe");
        let (app, setup) = if version == "1.0.5" {
            let setup = fs::read(workspace.join("releases/v1.0.5-rc.1/MAXI-SOUNDSET-v1.0.5-Setup.exe")).unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&setup)), "f7cb8d6f4a9a8f6a5dfb46e84c6343905c9d509ff196db2f0ade488d8e0ec3b6");
            (setup[15_253_855..15_253_855 + 22_617_088].to_vec(), setup)
        } else {
            let archive = archived_install::Archive::load(workspace, version).unwrap();
            (archive.app, archive.setup)
        };
        fs::write(&uninstaller, setup).unwrap();
        set_fixture_readonly(&uninstaller, true);
        fs::write(root.join("MaxiSoundSet.exe"), &app).unwrap();
        let mut installed = manifest(root).unwrap();
        installed.version = version.into();
        installed.sha256 = format!("{:x}", Sha256::digest(app));
        fs::write(root.join(MARKER), serde_json::to_vec(&installed).unwrap()).unwrap();
        platform::register(root, version, true, 42).unwrap();
    }

    #[test]
    fn legacy_readonly_standalone_retry_replaces_rc1_uninstaller() {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY;
        let (sandbox, root, setup, scope) = fixture();
        legacy_readonly_fixture(&root, "1.0.5");
        let uninstaller = root.join("Uninstall.exe");
        set_fixture_attributes(&uninstaller, FILE_ATTRIBUTE_READONLY.0);
        let attributes = fs::metadata(&uninstaller).unwrap().file_attributes();
        let settings_path = root.join("Data/settings.json");
        let settings = b"{ \"startup\": true, \"personal\": \"keep\" }\r\n";
        set_fixture_readonly(&setup, true);
        let options = Options { accepted: true, desktop: false, startup: true, integrated: false, english: true };

        let before = files(&root);
        let failure = install(&root, &setup, options.clone(), |_| {}).unwrap_err();
        assert!(format!("{failure:#}").contains("Existing settings are invalid"));
        assert_eq!(files(&root), before);
        assert_eq!(fs::metadata(&uninstaller).unwrap().file_attributes(), attributes);

        fs::write(&settings_path, settings).unwrap();
        let before = files(&root);
        platform::test_fail_registration_once();
        let integrated = Options { integrated: true, ..options.clone() };
        let failure = install(&root, &setup, integrated, |_| {}).unwrap_err();
        assert!(format!("{failure:#}").contains("Controlled isolated-test registration failure"), "{failure:#}");
        assert_eq!(files(&root), before);
        assert_eq!(fs::metadata(&uninstaller).unwrap().file_attributes(), attributes);

        let result = install(&root, &setup, options, |_| {});
        let generated_writable = !fs::metadata(&uninstaller).unwrap().permissions().readonly();
        let generated_bytes = fs::read(&uninstaller).unwrap();
        let source_bytes = fs::read(&setup).unwrap();
        let source_readonly = fs::metadata(&setup).unwrap().permissions().readonly();
        let settings_after = fs::read(&settings_path).unwrap();
        set_fixture_readonly(&uninstaller, false);
        set_fixture_readonly(&setup, false);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert!(generated_writable && source_readonly);
        assert_eq!(generated_bytes, source_bytes);
        assert_eq!(settings_after, settings);
    }

    #[test]
    fn legacy_readonly_update_rollback_restores_archived_uninstaller() {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY;
        let (sandbox, root, setup, scope) = fixture();
        legacy_readonly_fixture(&root, "1.0.4");
        let uninstaller = root.join("Uninstall.exe");
        set_fixture_attributes(&uninstaller, FILE_ATTRIBUTE_READONLY.0);
        let attributes = fs::metadata(&uninstaller).unwrap().file_attributes();
        let before = files(&root);

        let result = (|| -> Result<_> {
            preflight_update(&root, &setup, VERSION)?;
            platform::test_fail_registration_once();
            let failure = begin_update(&root, &setup, VERSION, &crate::update_handoff::token()?)
                .err().context("Expected the controlled metadata failure")?;
            assert!(format!("{failure:#}").contains("Controlled isolated-test metadata failure"));
            assert_eq!(fs::metadata(&uninstaller)?.file_attributes(), attributes);
            assert_eq!(files(&root), before);

            let mut update = begin_update(&root, &setup, VERSION, &crate::update_handoff::token()?)?;
            let writable = !fs::metadata(&uninstaller)?.permissions().readonly();
            update.rollback()?;
            Ok((writable, !update.stage.exists()))
        })();
        let restored_attributes = fs::metadata(&uninstaller).unwrap().file_attributes();
        let after = files(&root);
        set_fixture_attributes(&uninstaller, windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL.0);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();

        assert_eq!(result.unwrap(), (true, true));
        assert_eq!(restored_attributes, attributes);
        assert_eq!(before, after);
    }

    #[test]
    fn legacy_readonly_update_commit_discards_only_known_backup() {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY};

        let (sandbox, root, setup, scope) = fixture();
        legacy_readonly_fixture(&root, "1.0.3");
        let uninstaller = root.join("Uninstall.exe");
        set_fixture_attributes(&uninstaller, FILE_ATTRIBUTE_READONLY.0);
        assert_eq!(fs::metadata(&uninstaller).unwrap().file_attributes(), FILE_ATTRIBUTE_READONLY.0);
        let unrelated = root.join("personal.exe");
        fs::write(&unrelated, b"personal read-only file").unwrap();
        set_fixture_readonly(&unrelated, true);
        let update = begin_update(&root, &setup, VERSION, &crate::update_handoff::token().unwrap()).unwrap();
        let stage = update.stage.clone();
        let old = stage.join(UNINSTALLER_BACKUP);
        set_fixture_attributes(&old, FILE_ATTRIBUTE_READONLY.0);
        assert_eq!(fs::metadata(&old).unwrap().file_attributes(), FILE_ATTRIBUTE_READONLY.0);
        let result = update.commit();
        let stage_removed = !stage.exists();
        if old.exists() {
            set_fixture_attributes(&old, FILE_ATTRIBUTE_NORMAL.0);
        }
        assert_eq!(fs::read(&uninstaller).unwrap(), fs::read(&setup).unwrap());
        assert!(!fs::metadata(&uninstaller).unwrap().permissions().readonly());
        assert!(fs::metadata(&unrelated).unwrap().permissions().readonly());
        assert_eq!(fs::read(&unrelated).unwrap(), b"personal read-only file");
        set_fixture_readonly(&unrelated, false);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();
        assert!(result.is_ok(), "{result:#?}");
        assert!(stage_removed);
    }

    #[test]
    fn legacy_readonly_refuses_wrong_app_hardlink_and_junction() {
        use std::{os::windows::process::CommandExt, process::Command};
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        let (sandbox, root, setup, scope) = fixture();
        legacy_readonly_fixture(&root, "1.0.4");
        let uninstaller = root.join("Uninstall.exe");
        let app = root.join("MaxiSoundSet.exe");
        let options = Options { accepted: true, desktop: false, startup: true, integrated: false, english: true };
        let assert_refusal = |expected: &str| {
            let standalone = install(&root, &setup, options.clone(), |_| {
                panic!("Installation staged an invalid read-only target");
            }).unwrap_err();
            let update = preflight_update(&root, &setup, VERSION).unwrap_err();
            for failure in [standalone, update] {
                assert!(format!("{failure:#}").contains(expected), "{failure:#}");
            }
        };

        OpenOptions::new().write(true).open(&app).unwrap().write_all(b"X").unwrap();
        let before = files(&root);
        assert_refusal("Uninstall.exe");
        assert_eq!(files(&root), before);
        assert!(fs::metadata(&uninstaller).unwrap().permissions().readonly());
        OpenOptions::new().write(true).open(&app).unwrap().write_all(b"M").unwrap();

        let outside = sandbox.join("outside.exe");
        fs::hard_link(&uninstaller, &outside).unwrap();
        let before = files(&root);
        assert_refusal("Uninstall.exe");
        assert_eq!(files(&root), before);
        assert!(fs::metadata(&outside).unwrap().permissions().readonly());
        set_fixture_readonly(&outside, false);
        fs::remove_file(outside).unwrap();
        set_fixture_readonly(&uninstaller, true);

        let original = sandbox.join("original-uninstaller.exe");
        fs::rename(&uninstaller, &original).unwrap();
        let destination = sandbox.join("junction-target");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep.txt"), b"outside installation").unwrap();
        let junction = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/j", "Uninstall.exe", "..\\junction-target"])
            .current_dir(&root)
            .creation_flags(CREATE_NO_WINDOW.0)
            .output().unwrap();
        assert!(junction.status.success(), "{}", String::from_utf8_lossy(&junction.stderr));
        assert_refusal("Symbolic links/junctions");
        assert_eq!(fs::read(destination.join("keep.txt")).unwrap(), b"outside installation");
        assert!(fs::metadata(&original).unwrap().permissions().readonly());
        fs::remove_dir(&uninstaller).unwrap();
        set_fixture_readonly(&original, false);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn install_from_readonly_setup_can_retry_and_still_refuses_readonly_target() {
        let (sandbox, _, setup, scope) = fixture();
        let root = sandbox.join("fresh");
        let uninstaller = root.join("Uninstall.exe");
        let options = Options {
            accepted: true,
            desktop: false,
            startup: false,
            integrated: false,
            english: true,
        };
        let expected = fs::read(&setup).unwrap();
        set_fixture_readonly(&setup, true);

        install(&root, &setup, options.clone(), |_| {}).unwrap();
        let first = fs::read(&uninstaller).unwrap();
        let first_readonly = fs::metadata(&uninstaller).unwrap().permissions().readonly();
        fs::write(root.join("Data/other.bin"), [0, 1, 2, 255]).unwrap();
        let retry = install(&root, &setup, options.clone(), |_| {});
        let second = fs::read(&uninstaller).unwrap();
        let second_readonly = fs::metadata(&uninstaller).unwrap().permissions().readonly();

        set_fixture_readonly(&uninstaller, true);
        let before = files(&root);
        let refusal = install(&root, &setup, options, |_| {});
        let after = files(&root);
        let protected_readonly = fs::metadata(&uninstaller).unwrap().permissions().readonly();
        let source_readonly = fs::metadata(&setup).unwrap().permissions().readonly();
        let source = fs::read(&setup).unwrap();
        set_fixture_readonly(&uninstaller, false);
        set_fixture_readonly(&setup, false);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();

        assert_eq!(first, expected);
        assert!(!first_readonly, "install copied the source read-only attribute");
        assert!(retry.is_ok(), "retry failed: {retry:?}");
        assert_eq!(second, expected);
        assert!(!second_readonly);
        assert!(format!("{:#}", refusal.unwrap_err()).contains("Uninstall.exe"));
        assert!(protected_readonly);
        assert_eq!(before, after);
        assert_eq!(after.iter().find(|(name, _)| name == "Data/other.bin").unwrap().1, [0, 1, 2, 255]);
        assert!(source_readonly);
        assert_eq!(source, expected);
    }

    #[test]
    fn standalone_upgrade_keeps_pending_recovery_and_unchanged_settings_bytes() {
        let (sandbox, root, setup, scope) = fixture();
        let data = root.join("Data");
        let recovery_path = data.join("recovery.json");
        let settings_path = data.join("settings.json");
        let settings = b"{ \"startup\": true, \"mode\": 1, \"source_id\": \"cable\", \"output_id\": \"old-phone\", \"future\": {\"key\": 4} }\r\n";
        let marker = br#"{"volume_id":"old-phone","original_scalar":0.42,"source_id":"cable","original_defaults":["old-phone","cable","cable"],"routes":[{"role":0,"original_id":"old-phone","expected_id":"cable"}]}"#;
        let mut old_manifest = manifest(&root).unwrap();
        old_manifest.version = "1.0.4".into();
        fs::write(root.join(MARKER), serde_json::to_vec(&old_manifest).unwrap()).unwrap();
        fs::write(&settings_path, settings).unwrap();
        let options = Options { accepted: true, desktop: false, startup: true, integrated: false, english: true };

        fs::write(&recovery_path, b"unrecognized recovery").unwrap();
        assert!(install(&root, &setup, options.clone(), |_| {}).is_err());
        assert_eq!(manifest(&root).unwrap().version, "1.0.4");
        assert_eq!(fs::read(&settings_path).unwrap(), settings);
        assert_eq!(fs::read(&recovery_path).unwrap(), b"unrecognized recovery");

        fs::write(&recovery_path, marker).unwrap();
        install(&root, &setup, options, |_| {}).unwrap();
        assert_eq!(manifest(&root).unwrap().version, VERSION);
        assert_eq!(fs::read(root.join("MaxiSoundSet.exe")).unwrap(), APP);
        assert_eq!(fs::read(settings_path).unwrap(), settings);
        assert_eq!(fs::read(recovery_path).unwrap(), marker);
        assert_eq!(fs::read(data.join("other.bin")).unwrap(), [0, 1, 2, 255]);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    #[ignore = "inert worker launched by the installer running-target regression test"]
    fn install_running_fixture_child() {
        use std::io::Read;
        assert_eq!(
            std::env::current_exe().unwrap().file_name().unwrap(),
            "MaxiSoundSet.exe"
        );
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn install_refuses_running_target_before_and_after_staging_then_retries() {
        use std::{os::windows::process::CommandExt, process::{Command, Stdio}};
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        let (sandbox, root, setup, scope) = fixture();
        let executable = root.join("MaxiSoundSet.exe");
        fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        fs::write(root.join("Data/settings.json"), r#"{"personal":"keep"}"#).unwrap();
        let before = files(&root);
        let options = Options {
            accepted: true, desktop: false, startup: false, integrated: false, english: true,
        };
        let spawn = || {
            Command::new(&executable)
                .args(["--exact", "--ignored", "operations::update_tests::install_running_fixture_child"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW.0)
                .spawn()
                .unwrap()
        };
        let assert_stopped_install = |result: Result<PathBuf>| {
            let error = result.unwrap_err();
            assert!(error.is::<InstallAppRunning>(), "{error:#}");
            assert_eq!(files(&root), before);
            assert!(!fs::read_dir(&root).unwrap().any(|entry| {
                entry.unwrap().file_name().to_string_lossy().starts_with(".maxi-stage-")
            }));
        };

        let mut child = spawn();
        assert!(install_target_running(&root).unwrap());
        let case_alias = sandbox.join("I");
        if case_alias.is_dir() {
            assert!(install_target_running(&case_alias).unwrap());
        }
        fs::write(sandbox.join("MaxiSoundSet.exe"), b"separate image path").unwrap();
        assert!(!crate::running_app::is_running(&sandbox).unwrap());
        assert_stopped_install(install(&root, &setup, options.clone(), |_| {
            panic!("install started staging while the target was running");
        }));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());

        let mut reopened = None;
        let result = install(&root, &setup, options.clone(), |_| {
            if reopened.is_none() {
                reopened = Some(spawn());
            }
        });
        assert_stopped_install(result);
        let mut child = reopened.expect("install must stage before the second check");
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());

        assert!(!install_target_running(&root).unwrap());
        assert_eq!(install(&root, &setup, options, |_| {}).unwrap(), root);
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("Data/settings.json")).unwrap()).unwrap();
        assert_eq!(settings["personal"], "keep");
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test] fn update_keeps_data_and_startup_bytes_until_commit() {
        let (sandbox,root,setup,scope) = fixture(); let before = files(&root); let startup = platform::text(platform::RUN_KEY,"MaxiSoundSet").unwrap();
        set_fixture_readonly(&setup, true);
        let links = platform::shortcut_paths(true).unwrap();
        for (path,_) in &links { fs::create_dir_all(path.parent().unwrap()).unwrap(); fs::write(path,b"owned shortcut exact bytes\0\xff").unwrap(); }
        let link_bytes: Vec<_> = links.iter().map(|(path,_)|(path.clone(),fs::read(path).unwrap())).collect();
        let transaction = begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),contents()).unwrap();
        assert!(transaction.stage.join("old-MaxiSoundSet.exe").exists());
        let uninstaller = root.join("Uninstall.exe");
        assert_eq!(fs::read(&uninstaller).unwrap(), fs::read(&setup).unwrap());
        assert!(!fs::metadata(&uninstaller).unwrap().permissions().readonly());
        for (name,bytes) in before.iter().filter(|(n,_)|n.starts_with("Data/")) { assert_eq!(&fs::read(root.join(name)).unwrap(),bytes); }
        assert_eq!(platform::text(platform::RUN_KEY,"MaxiSoundSet").unwrap(),startup); assert_eq!(platform::text(platform::UNINSTALL_KEY,"DisplayVersion").unwrap(),Some("1.0.3".into()));
        for (path,bytes) in link_bytes { assert_eq!(fs::read(path).unwrap(),bytes); }
        let stage = transaction.stage.clone(); transaction.commit().unwrap(); assert!(!stage.exists());
        assert!(fs::metadata(&setup).unwrap().permissions().readonly());
        set_fixture_readonly(&setup, false);
        drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn late_metadata_failure_rolls_back_exact_owned_files_and_data() {
        let (sandbox,root,setup,scope) = fixture(); let before = files(&root); let startup = platform::text(platform::RUN_KEY,"MaxiSoundSet").unwrap();
        platform::test_fail_registration_once();
        let error = begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),contents()).err().unwrap();
        assert!(format!("{error:#}").contains("Controlled isolated-test metadata failure"));
        assert_eq!(files(&root),before); assert_eq!(platform::text(platform::RUN_KEY,"MaxiSoundSet").unwrap(),startup); assert_eq!(platform::text(platform::UNINSTALL_KEY,"DisplayVersion").unwrap(),Some("1.0.2".into()));
        drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn missing_staged_member_rolls_back_partial_replacement() {
        let (sandbox,root,setup,scope) = fixture(); let before = files(&root); let mut input = contents(); input.retain(|(n,_)|*n!="LICENSE.txt");
        assert!(begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),input).is_err()); assert_eq!(files(&root),before); drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn update_rollback_restores_metadata_and_payload() {
        let (sandbox,root,setup,scope) = fixture(); let before = files(&root);
        set_fixture_readonly(&setup, true);
        let mut transaction = begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),contents()).unwrap();
        transaction.rollback_files().unwrap(); assert_eq!(files(&root),before); assert_eq!(platform::text(platform::UNINSTALL_KEY,"DisplayVersion").unwrap(),Some("1.0.2".into()));
        assert!(fs::metadata(&setup).unwrap().permissions().readonly());
        set_fixture_readonly(&setup, false);
        drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn failed_file_rollback_keeps_every_backup_and_retry_skips_restored_files() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (sandbox, root, setup, scope) = fixture();
        let before = files(&root);
        let token = crate::update_handoff::token().unwrap();
        let mut transaction =
            begin_update_payload(&root, &setup, "1.0.3", &token, contents()).unwrap();
        let staged = transaction.stage.clone();
        let updated_uninstaller = fs::read(root.join("Uninstall.exe")).unwrap();

        // Let the first replacement finish, then deny replacing the next file.
        let lock = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0)
            .open(root.join("Uninstall.exe")).unwrap();
        let error = transaction.rollback().unwrap_err();
        assert!(format!("{error:#}").contains("Restoring Uninstall.exe"));
        assert_eq!(fs::read(root.join("MaxiSoundSet.exe")).unwrap(), before[0].1);
        assert_eq!(fs::read(root.join("Uninstall.exe")).unwrap(), updated_uninstaller);
        for (name, bytes) in &before[..FILES.len() + 1] {
            assert_eq!(&fs::read(staged.join(format!("old-{name}"))).unwrap(), bytes);
        }
        assert_eq!(platform::text(platform::UNINSTALL_KEY, "DisplayVersion").unwrap().as_deref(), Some("1.0.3"));
        drop(lock);

        // Lock the already-restored file. Retrying must never replace it again.
        let restored_lock = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0)
            .open(root.join("MaxiSoundSet.exe")).unwrap();
        transaction.rollback().unwrap();
        assert_eq!(files(&root), before);
        assert_eq!(platform::text(platform::UNINSTALL_KEY, "DisplayVersion").unwrap().as_deref(), Some("1.0.2"));
        assert!(!staged.exists());
        drop(restored_lock);
        drop(scope);
        fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn update_target_rejects_other_root_hash_and_manifest_before_replacement() {
        let (sandbox,root,_,scope) = fixture(); let exe = root.join("MaxiSoundSet.exe");
        assert!(crate::update_handoff::validate_target(&root,&exe).is_ok()); assert!(crate::update_handoff::validate_target(&sandbox,&exe).is_err());
        fs::write(&exe,b"tampered own source fixture").unwrap(); assert!(crate::update_handoff::validate_target(&root,&exe).is_err()); drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn update_preflight_wrong_payload_version_never_changes_owned_files() {
        let (sandbox,root,setup,scope) = fixture(); let before = files(&root);
        assert!(preflight_update(&root,&setup,"9.9.9").is_err()); assert_eq!(files(&root),before);
        assert_eq!(platform::text(platform::UNINSTALL_KEY,"DisplayVersion").unwrap(),Some("1.0.2".into())); drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn update_cleanup_rejects_unowned_stage_member_and_keeps_backups() {
        let (sandbox,root,setup,scope) = fixture();
        let transaction = begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),contents()).unwrap();
        let stage = transaction.stage.clone(); fs::write(stage.join("unowned.bin"),b"must keep").unwrap();
        assert!(transaction.commit().is_err()); assert!(stage.join("old-MaxiSoundSet.exe").exists()); assert_eq!(fs::read(stage.join("unowned.bin")).unwrap(),b"must keep");
        drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn update_pending_recovery_retains_backups_without_file_replacement() {
        let (sandbox,root,setup,scope) = fixture();
        let mut transaction = begin_update_payload(&root,&setup,"1.0.3",&crate::update_handoff::token().unwrap(),contents()).unwrap(); let before = files(&root);
        fs::write(root.join("Data/recovery.json"),b"invalid fixture recovery").unwrap();
        assert!(transaction.rollback().is_err()); assert_eq!(files(&root),before); assert!(transaction.stage.join("old-MaxiSoundSet.exe").exists());
        drop(scope); fs::remove_dir_all(sandbox).unwrap();
    }
}

#[cfg(test)]
pub(crate) mod archived_install {
    use super::*;

    pub(crate) struct Archive {
        pub version: &'static str,
        pub app: Vec<u8>,
        pub setup: Vec<u8>,
        pub app_sha256: &'static str,
        app_path: PathBuf,
        setup_path: PathBuf,
        setup_sha256: &'static str,
        embedded_offset: usize,
    }

    impl Archive {
        pub(crate) fn load(workspace: &Path, version: &'static str) -> Result<Self> {
            let (app_name, setup_name, app_sha256, setup_sha256, embedded_offset) = match version {
                "1.0.3" => (
                    "releases/v1.0.3/MAXI-SOUNDSET-v1.0.3.exe",
                    "releases/v1.0.3/MAXI-SOUNDSET-v1.0.3-Setup.exe",
                    "c71f3d2573ad848dca778e38479293e39b15f5e294401ef255dfb8609b8da5e5",
                    "b3b569033751dd7aa6363defbaee7e2ca2fa608216357271274a1f54f0f8dd30",
                    16_221_926,
                ),
                "1.0.4" => (
                    "build/candidates/1.0.4-dev-tray-keyboard-safety/MAXI-SOUNDSET-v1.0.4-dev.exe",
                    "releases/v1.0.4/MAXI-SOUNDSET-v1.0.4-Setup.exe",
                    "9e4f8acfe9e0aafd08d30335b62b31176a69c6fe4c9efc103a0f8ecbff483401",
                    "0101ff3f97ecec7190067ec09e74e1f17668fa00e27cbc52d4a8b9d772365a37",
                    15_257_398,
                ),
                _ => bail!("No reviewed archive for version {version}"),
            };
            let app_path = crate::update_handoff::canonical(&workspace.join(app_name))?;
            let setup_path = crate::update_handoff::canonical(&workspace.join(setup_name))?;
            let app = fs::read(&app_path)?;
            let setup = fs::read(&setup_path)?;
            for (image, digest) in [(&app, app_sha256), (&setup, setup_sha256)] {
                ensure!(
                    format!("{:x}", Sha256::digest(image)) == digest
                        && crate::update_handoff::payload_version(image)? == version,
                    "Released {version} archive hash or PE version differs"
                );
            }
            ensure!(
                setup.get(embedded_offset..embedded_offset + app.len()) == Some(app.as_slice()),
                "Archived application is not the exact release Setup payload"
            );
            Ok(Self { version, app, setup, app_sha256, app_path, setup_path, setup_sha256, embedded_offset })
        }

        pub(crate) fn receipt(&self) -> serde_json::Value {
            serde_json::json!({
                "version": self.version,
                "app_source": self.app_path,
                "setup_source": self.setup_path,
                "app_sha256": self.app_sha256,
                "setup_sha256": self.setup_sha256,
                "app_offset_in_setup": self.embedded_offset,
                "app_bytes": self.app.len(),
            })
        }

        pub(crate) fn verify_unchanged(&self) -> Result<()> {
            ensure!(
                fs::read(&self.app_path)? == self.app && fs::read(&self.setup_path)? == self.setup,
                "Released {} source files changed",
                self.version
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod native_upgrade_verification {
    use super::*;
    use archived_install::Archive;
    use std::collections::BTreeMap;

    type Tree = BTreeMap<PathBuf, Vec<u8>>;

    #[derive(Clone, Copy)]
    enum TransactionCase {
        Commit,
        MetadataFailure,
        PostStagingRollback,
    }

    impl TransactionCase {
        fn name(self) -> &'static str {
            match self {
                Self::Commit => "commit",
                Self::MetadataFailure => "controlled-metadata-failure-rollback",
                Self::PostStagingRollback => "post-staging-rollback",
            }
        }
    }

    fn tree(root: &Path, directory: &Path) -> Result<Tree> {
        no_links(directory)?;
        let mut files = Tree::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            no_links(&path)?;
            if entry.file_type()?.is_dir() {
                files.extend(tree(root, &path)?);
            } else {
                ensure!(entry.file_type()?.is_file(), "Unexpected fixture member: {}", path.display());
                files.insert(path.strip_prefix(root)?.into(), fs::read(path)?);
            }
        }
        Ok(files)
    }
    fn hashes(files: &Tree) -> serde_json::Value {
        serde_json::Value::Array(files.iter().map(|(path, bytes)| {
            serde_json::json!({"path":path,"size":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes))})
        }).collect())
    }
    fn preserved(files: &Tree) -> Tree {
        files.iter().filter(|(path, _)| !FILES.iter().chain([&MARKER]).any(|name| path.as_path() == Path::new(name)))
            .map(|(path, bytes)| (path.clone(), bytes.clone())).collect()
    }
    fn stable_registry(record: &serde_json::Value) -> serde_json::Value {
        let mut stable = record.clone();
        stable["values"].as_array_mut().unwrap().retain(|value| {
            !["DisplayVersion", "EstimatedSize"].contains(&value["name"].as_str().unwrap())
        });
        stable
    }
    fn no_stage(root: &Path) -> Result<()> {
        for entry in fs::read_dir(root)? {
            ensure!(!entry?.file_name().to_string_lossy().starts_with(".maxi-update-"), "Update stage was retained");
        }
        Ok(())
    }
    fn run_case(directory: &Path, old: &Archive, setup: &Path, case: TransactionCase) -> Result<serde_json::Value> {
        // A fresh private directory is retained as evidence. TestScope removes only its
        // Desktop/Programs and nonce registry subtree when this same-thread scope ends.
        fs::create_dir(directory)?;
        let directory = local_canonical(directory)?;
        no_links(&directory)?;
        let root = directory.join("App");
        fs::create_dir_all(root.join("Data/logs"))?;
        let root = local_canonical(&root)?;
        let _scope = platform::TestScope::new(&directory, true)?;
        let _com = platform::Com::new().context("Native Shell Link COM is unavailable; no emulated fallback is permitted")?;
        let _lease = platform::acquire_root_lease(&root)?;
        for (name, bytes) in payload() { fs::write(root.join(name), bytes)?; }
        fs::write(root.join("MaxiSoundSet.exe"), &old.app)?;
        fs::write(root.join("Uninstall.exe"), &old.setup)?;
        fs::write(root.join("Data/settings.json"), br#"{
  "startup": true, "english": true, "target": 67, "boost_db": 19,
  "hotkeys": [
    {"enabled":true,"modifiers":3,"virtual_key":119},
    {"enabled":true,"modifiers":6,"virtual_key":38},
    {"enabled":true,"modifiers":6,"virtual_key":40},
    {"enabled":false,"modifiers":1,"virtual_key":45},
    {"enabled":true,"modifiers":1,"virtual_key":36},
    {"enabled":true,"modifiers":1,"virtual_key":46},
    {"enabled":true,"modifiers":3,"virtual_key":76},
    {"enabled":true,"modifiers":6,"virtual_key":76},
    {"enabled":true,"modifiers":3,"virtual_key":69},
    {"enabled":true,"modifiers":6,"virtual_key":69},
    {"enabled":true,"modifiers":3,"virtual_key":84},
    {"enabled":true,"modifiers":0,"virtual_key":175},
    {"enabled":true,"modifiers":0,"virtual_key":174},
    {"enabled":false,"modifiers":0,"virtual_key":173}
  ],
  "user_extension": {"keep": "exact whitespace and unknown keys"}
}
"#)?;
        fs::write(root.join("Data/hotkeys.json"), b"{\"personal\":\"Alt+F9\"}\r\n")?;
        fs::write(root.join("Data/other.bin"), [0, 1, 127, 255, 0])?;
        fs::write(root.join("Data/logs/session.log"), b"personal log\r\n\0\xff")?;
        fs::write(root.join("unrelated.txt"), b"user-owned unrelated file\r\n")?;
        let old_manifest = Manifest { identity:MAGIC.into(), root:root.clone(), version:old.version.into(),
            files:FILES.iter().map(|name|name.to_string()).collect(), desktop:true, startup:true,
            integrated:true, sha256:old.app_sha256.into() };
        fs::write(root.join(MARKER), serde_json::to_vec_pretty(&old_manifest)?)?;
        platform::register(&root, old.version, true, 42)?;
        let startup = format!("\"{}\" --startup  --fixture-preserve", root.join("MaxiSoundSet.exe").display());
        platform::test_set_startup(&startup)?;
        let links = platform::shortcut_paths(true)?;
        for (path, target) in &links {
            ensure!(path.starts_with(directory.join("Desktop")) || path.starts_with(directory.join("Programs")), "Shortcut escaped fixture");
            no_links(path)?;
            fs::create_dir_all(path.parent().context("Missing fixture shortcut parent")?)?;
            platform::shortcut(path, &root.join(target)).context("Native Shell Link creation failed; no emulated fallback is permitted")?;
            ensure!(platform::same(&platform::shortcut_target(path)?, &root.join(target)), "Native Shell Link target differs");
        }
        let link_bytes: Vec<_> = links.iter().map(|(path, _)| Ok((path.clone(), fs::read(path)?))).collect::<Result<_>>()?;
        let before = tree(&root, &root)?;
        let registry_before = platform::test_native_registry_record()?;
        // validate_target verifies identity, root, full owned-file list and authentic
        // old payload hash. The real preflight then verifies embedded PE/version,
        // isolated registered root, permissions, absence of links and retained stages.
        let (_, validated) = crate::update_handoff::validate_target(&root, &root.join("MaxiSoundSet.exe"))?;
        ensure!(validated.version == old.version, "Old installation version differs");
        ensure!(crate::cable_evidence::recovery(&root.join("Data")) == crate::cable_evidence::Recovery::Clear, "Fixture recovery is not clear");
        preflight_update(&root, setup, VERSION)?;
        ensure!(tree(&root, &root)? == before && platform::test_native_registry_record()? == registry_before, "Preflight changed fixture state");
        let token = crate::update_handoff::token()?;
        if matches!(case, TransactionCase::MetadataFailure) {
            platform::test_fail_registration_once();
            let error = begin_update(&root, setup, VERSION, &token).err().context("Controlled metadata failure did not occur")?;
            ensure!(format!("{error:#}").contains("Controlled isolated-test metadata failure"), "Unexpected update error: {error:#}");
            ensure!(tree(&root, &root)? == before, "Rollback changed owned files, Data or unrelated bytes");
            ensure!(platform::test_native_registry_record()? == registry_before, "Rollback changed native registry types/bytes");
        } else {
            let mut transaction = begin_update(&root, setup, VERSION, &token)?;
            ensure!(transaction.previous_version == old.version, "Transaction previous version differs");
            let stage = transaction.stage.clone();
            ensure!(stage == root.join(format!(".maxi-update-{token}")) && stage.is_dir(), "Transaction backup stage differs from the owned token path");
            let stage_files = tree(&stage, &stage)?;
            ensure!(stage_files.len() == FILES.len() + 2, "Unexpected transaction backup stage member");
            for name in FILES.into_iter().chain([MARKER]) {
                ensure!(stage_files.get(Path::new(&format!("old-{name}"))) == before.get(Path::new(name)), "Transaction backup differs: {name}");
            }
            let staged_record: serde_json::Value = crate::update_handoff::read_json(&stage.join("transaction.json"))?;
            ensure!(staged_record["token"] == token && staged_record["state"] == "staging", "Transaction stage record differs");
            let upgraded = fs::read(root.join("MaxiSoundSet.exe"))?;
            ensure!(crate::update_handoff::payload_version(&upgraded)? == VERSION && upgraded == APP, "New app version or embedded bytes differ");
            let (_, updated) = crate::update_handoff::validate_target(&root, &root.join("MaxiSoundSet.exe"))?;
            ensure!(updated.version == VERSION && updated.sha256 == format!("{:x}",Sha256::digest(APP)), "Updated manifest differs");
            for (name, bytes) in payload() { ensure!(fs::read(root.join(name))? == bytes, "Updated payload differs: {name}"); }
            ensure!(fs::read(root.join("Uninstall.exe"))? == fs::read(setup)?, "Updated uninstaller differs from built test executable");
            // Live transaction backups are intentionally present here. Exclude only
            // this verified stage; every other file remains in the preservation check.
            let mut live_files = tree(&root, &root)?;
            let relative_stage = stage.strip_prefix(&root)?;
            live_files.retain(|path, _| !path.starts_with(relative_stage));
            ensure!(preserved(&live_files) == preserved(&before), "Upgrade changed Data, hotkeys or unrelated bytes");
            let registry_after = platform::test_native_registry_record()?;
            ensure!(stable_registry(&registry_after) == stable_registry(&registry_before), "Upgrade changed unrelated registry/startup types or bytes");
            ensure!(platform::text(platform::UNINSTALL_KEY, "DisplayVersion")?.as_deref() == Some(VERSION), "Native upgrade metadata version differs");
            let expected_size = ((APP.len() as u64 + fs::metadata(setup)?.len()) / 1024).min(u32::MAX as u64) as u32;
            let size = registry_after["values"].as_array().unwrap().iter().find(|value|value["name"] == "EstimatedSize").context("Missing native EstimatedSize")?;
            ensure!(size["value"]["kind"] == 4 && size["value"]["bytes"] == serde_json::json!(expected_size.to_le_bytes()), "Native size metadata differs");
            if matches!(case, TransactionCase::PostStagingRollback) {
                let recovery = root.join("Data/recovery.json");
                let marker = br#"{"volume_id":"","original_scalar":0.0,"source_id":"","original_defaults":[]}"#;
                fs::write(&recovery, marker)?;
                let error = transaction.rollback().expect_err("A pending marker must block rollback");
                ensure!(
                    format!("{error:#}").contains("Audio recovery is not clear")
                        && fs::read(&recovery)? == marker
                        && tree(&stage, &stage)? == stage_files
                        && fs::read(root.join("MaxiSoundSet.exe"))? == APP,
                    "Refused rollback must preserve the marker, new payload and old backups"
                );
                // A synthetic marker models recovery completed after staging.
                // File rollback must preserve the current Data directory.
                fs::remove_file(recovery)?;
                let changed_settings = concat!(
                    r#"{"startup":true,"mode":1,"output_id":"fixture-output","target":17}"#,
                    "\r\n"
                ).as_bytes();
                fs::write(root.join("Data/settings.json"), changed_settings)?;
                transaction.rollback()?;
                let mut expected = before.clone();
                expected.insert(PathBuf::from("Data/settings.json"), changed_settings.to_vec());
                ensure!(tree(&root, &root)? == expected, "Post-staging rollback changed Data or failed to restore the old payload");
                ensure!(platform::test_native_registry_record()? == registry_before, "Post-staging rollback changed native registry types/bytes");
                let (_, restored) = crate::update_handoff::validate_target(&root, &root.join("MaxiSoundSet.exe"))?;
                ensure!(restored.version == old.version && restored.sha256 == old.app_sha256, "Rolled-back app identity differs from the released archive");
            } else {
                transaction.commit()?;
                let committed_app = fs::read(root.join("MaxiSoundSet.exe"))?;
                ensure!(committed_app == APP && crate::update_handoff::payload_version(&committed_app)? == VERSION, "Committed app hash/version differs");
                ensure!(preserved(&tree(&root, &root)?) == preserved(&before), "Commit changed Data, hotkeys or unrelated bytes");
            }
            ensure!(!stage.exists(), "Finished transaction retained its backup stage");
        }
        no_stage(&root)?;
        ensure!(platform::text(platform::RUN_KEY, "MaxiSoundSet")?.as_deref() == Some(startup.as_str()), "Startup string changed");
        for (path, bytes) in &link_bytes { ensure!(&fs::read(path)? == bytes, "Native Shell Link bytes changed"); }
        let after = tree(&root, &root)?;
        let record = serde_json::json!({"case":case.name(),"old_version":old.version,"new_version":VERSION,
            "root":root,"status":"passed","old_app_sha256":old.app_sha256,"new_app_sha256":format!("{:x}",Sha256::digest(APP)),
            "before_files":hashes(&before),"after_files":hashes(&after),"registry_before":registry_before,
            "registry_after":platform::test_native_registry_record()?,"stage_removed":true,"app_or_helper_launched":false,
            "native_shell_links":link_bytes.iter().map(|(path,bytes)|serde_json::json!({"path":path,"bytes":bytes,"sha256":format!("{:x}",Sha256::digest(bytes))})).collect::<Vec<_>>()});
        fs::write(directory.join("evidence.json"), serde_json::to_vec_pretty(&record)?)?;
        Ok(record)
    }

    /// Explicitly opt in with the evidence directory. This verifies the native
    /// transaction only; it deliberately never invokes helper handoff/app health.
    #[test]
    #[ignore = "requires workspace MAXI_NATIVE_UPGRADE_DIR and release archives; writes private HKCU/Shell Link fixtures"]
    fn native_archived_installs_upgrade_and_roll_back() -> Result<()> {
        let workspace = local_canonical(Path::new(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).context("Missing workspace root")?)?;
        let requested = PathBuf::from(std::env::var_os("MAXI_NATIVE_UPGRADE_DIR").context("Set MAXI_NATIVE_UPGRADE_DIR to an existing workspace evidence directory")?);
        safe_root(&requested)?;
        let evidence = local_canonical(&requested)?;
        ensure!(evidence.is_dir() && evidence.starts_with(&workspace) && evidence != workspace, "Evidence directory must be strictly within this workspace");
        ensure!(crate::update_handoff::payload_version(APP)? == VERSION, "The installer must embed the PE of the candidate version");
        let archives = [Archive::load(&workspace, "1.0.3")?, Archive::load(&workspace, "1.0.4")?];
        let setup = crate::update_handoff::canonical(&std::env::current_exe()?)?;
        let setup_bytes = fs::read(&setup)?;
        ensure!(setup_bytes.starts_with(b"MZ"), "Source setup is not the built native test executable");
        let run = evidence.join(format!("native-upgrade-{}", nonce()));
        fs::create_dir(&run)?;
        no_links(&run)?;
        let mut cases = Vec::new();
        let result = (|| -> Result<()> {
            for old in &archives {
                for case in [TransactionCase::Commit, TransactionCase::MetadataFailure, TransactionCase::PostStagingRollback] {
                    let directory = run.join(format!("{}-{}", old.version, case.name()));
                    cases.push(run_case(&directory, old, &setup, case)?);
                }
                old.verify_unchanged()?;
            }
            Ok(())
        })();
        let report = serde_json::json!({"status":if result.is_ok(){"passed"}else{"failed"},"error":result.as_ref().err().map(|error|format!("{error:#}")),
            "scope":"Native in-process preflight/file transaction/HKCU/Shell Link preservation; no app launch, handoff or health check",
            "released_archives":archives.iter().map(Archive::receipt).collect::<Vec<_>>(),
            "source_test_executable":setup,"source_test_sha256":format!("{:x}",Sha256::digest(&setup_bytes)),"cases":cases});
        fs::write(run.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
        eprintln!("Native upgrade evidence: {}", run.join("report.json").display());
        result
    }
}

fn checked_tree(root: &Path, path: &Path) -> Result<()> {
    ensure!(
        path.starts_with(root) && path != root,
        "Invalid data removal path"
    );
    no_links(path)?;
    for entry in fs::read_dir(path)? {
        let p = entry?.path();
        no_links(&p)?;
        if p.is_dir() {
            checked_tree(root, &p)?
        }
    }
    Ok(())
}
pub fn uninstall(root: &Path, delete_data: bool, mut progress: impl FnMut(f32)) -> Result<()> {
    uninstall_with_options(root, crate::cable::UninstallOptions { delete_data, ..Default::default() }, &mut progress)
}
pub fn uninstall_with_options(root: &Path, options: crate::cable::UninstallOptions, progress: impl FnMut(f32)) -> Result<()> {
    uninstall_with_cable_report(root, options, progress, |_|{})
}
pub fn uninstall_with_cable_report(root: &Path, options: crate::cable::UninstallOptions, progress: impl FnMut(f32), report: impl FnMut(crate::cable::Outcome)) -> Result<()> {
    uninstall_coordinated(root, options, progress, report, |root, selected, report| {
        crate::cable::run_removal(&mut crate::cable::NativeRemoval::new(root), selected, report)
    })
}
pub fn uninstall_with_output_report(root: &Path, options: crate::cable::UninstallOptions, destination: &str, progress: impl FnMut(f32), report: impl FnMut(crate::cable::Outcome)) -> Result<()> {
    let mut detail = None;
    let result = uninstall_coordinated(root, options, progress, report, |root,selected,report| {
        let (outcome,reason) = crate::cable::run_removal_to_output(&mut crate::cable::NativeRemoval::new(root),selected,destination,report);
        detail = reason;
        outcome
    });
    match detail {Some(detail) => result.context(detail),None => result}
}
pub(crate) fn validate_removal_root(root: &Path) -> Result<()> {
    let canonical = local_canonical(&safe_root(root)?)?;
    manifest(&canonical)?;
    validate_data_directory(&canonical)?;
    ensure!(crate::cable_evidence::recovery(&canonical.join("Data")) == crate::cable_evidence::Recovery::Clear, "Audio recovery could not be verified. Open the app and use Stop / Exit before uninstalling.");
    Ok(())
}
fn uninstall_coordinated(root: &Path, options: crate::cable::UninstallOptions, mut progress: impl FnMut(f32), mut report: impl FnMut(crate::cable::Outcome), mut cable_stage: impl FnMut(&Path, bool, &mut dyn FnMut(crate::cable::Outcome)) -> crate::cable::Outcome) -> Result<()> {
    let _root_lease = platform::acquire_root_lease(root)?;
    let delete_data = options.delete_data;
    let root = local_canonical(&safe_root(root)?)?;
    manifest(&root)?;
    validate_data_directory(&root)?;
    ensure!(
        !crate::running_app::is_running(&root)?,
        "MAXI SOUNDSET is running. Close the software before uninstalling."
    );
    ensure!(
        crate::cable_evidence::recovery(&root.join("Data")) == crate::cable_evidence::Recovery::Clear,
        "Restore audio by opening the app and using Stop / Exit app before removing it"
    );
    for n in FILES.into_iter().chain([MARKER]) {
        writable(&root.join(n))?
    }
    let data = root.join("Data");
    if delete_data && data.exists() {
        checked_tree(&root, &data)?
    }
    // All cable preparation/official action is before app/data/registry mutations.
    let cable_outcome = cable_stage(&root, options.remove_cable, &mut report);
    ensure!(cable_outcome.permits_app_removal(), "{} {}", cable_outcome.message(options.english), crate::cable::retry_message(options.english));
    // Official setup may have taken time. Revalidate app/recovery and ownership.
    let m = manifest(&root)?;
    validate_data_directory(&root)?;
    ensure!(!crate::running_app::is_running(&root)?, "MAXI SOUNDSET is running. Close it before uninstalling.");
    ensure!(crate::cable_evidence::recovery(&data) == crate::cable_evidence::Recovery::Clear, "Audio recovery could not be verified. Open the app and use Stop / Exit before uninstalling.");
    for n in FILES.into_iter().chain([MARKER]) { writable(&root.join(n))?; }
    if delete_data && data.exists() { checked_tree(&root, &data)?; }
    let _com = if m.integrated {
        Some(platform::Com::new()?)
    } else {
        None
    };
    let links = if m.integrated {
        platform::shortcut_paths(m.desktop)?
    } else {
        vec![]
    };
    // Detach known files atomically before removing integration; unknown files are untouched.
    let trash = root.join(format!(".maxi-remove-{}", nonce()));
    fs::create_dir(&trash)?;
    let mut moved = Vec::new();
    for n in FILES.into_iter().chain([MARKER]) {
        if root.join(n).exists() {
            if let Err(e) = fs::rename(root.join(n), trash.join(n)) {
                for old in moved.iter().rev() {
                    let _ = fs::rename(trash.join(old), root.join(old));
                }
                let _ = fs::remove_dir(&trash);
                return Err(e.into());
            }
            moved.push(n)
        }
    }
    let result = (|| -> Result<()> {
        if m.integrated {
            for (p, t) in &links {
                if p.exists()
                    && platform::shortcut_target(p)
                        .is_ok_and(|target| platform::same(&target, &root.join(t)))
                {
                    fs::remove_file(p)?
                }
            }
            platform::unregister(&root)?;
        }
        if delete_data && data.exists() {
            fs::remove_dir_all(&data)?;
        }
        for (i, n) in moved.iter().enumerate() {
            fs::remove_file(trash.join(n))?;
            progress((i + 1) as f32 / moved.len() as f32)
        }
        fs::remove_dir(&trash)?;
        let _ = fs::remove_dir(&root);
        Ok(())
    })();
    if let Err(e) = result {
        for n in &moved {
            if trash.join(n).exists() {
                let _ = fs::rename(trash.join(n), root.join(n));
            }
        }
        return Err(e);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_and_drive_root_rejected() {
        assert!(safe_root(Path::new("C:\\")).is_err());
        assert!(safe_root(Path::new("relative")).is_err());
        assert!(safe_root(Path::new("C:\\Temp\\..\\Other")).is_err());
    }
    #[test]
    fn agreement_is_required() {
        let r = install(
            Path::new("C:\\Temp\\MAXI"),
            Path::new("none"),
            Options {
                accepted: false,
                desktop: false,
                startup: false,
                integrated: false,
                english: false,
            },
            |_| {},
        );
        assert!(r.is_err())
    }
}

#[cfg(test)]
mod un04_tests {
    use super::*;
    use crate::cable::{Outcome, UninstallOptions};
    fn snapshot(root: &Path) -> Vec<(PathBuf,Vec<u8>)> {
        let mut result=vec![];for entry in fs::read_dir(root).unwrap(){let p=entry.unwrap().path();if p.is_dir(){result.extend(snapshot(&p));}else{result.push((p.clone(),fs::read(p).unwrap()));}}
        result.sort_by(|a,b|a.0.cmp(&b.0));result
    }
    fn fixture() -> (PathBuf,PathBuf,crate::platform::TestScope) {
        let sandbox=std::env::current_dir().unwrap().join(format!("un04-fixture-{}",nonce()));let root=sandbox.join("App");fs::create_dir_all(root.join("Data")).unwrap();
        let scope=crate::platform::TestScope::new(&sandbox,false).unwrap();
        for name in FILES {fs::write(root.join(name),"fixture").unwrap();}
        fs::write(root.join("Data/settings.json"),"preserve personal settings").unwrap();fs::write(root.join("Data/log.txt"),"preserve personal log").unwrap();fs::write(root.join("unrelated.txt"),"unrelated").unwrap();
        fs::write(root.join(MARKER),serde_json::to_vec(&serde_json::json!({"identity":MAGIC,"root":root,"version":"1.0.3","files":FILES,"desktop":true,"startup":true,"integrated":true,"sha256":"fixture"})).unwrap()).unwrap();
        crate::platform::register(&root,"1.0.3",true,1).unwrap();(sandbox,root,scope)
    }
    #[test] fn uninstall_data_file_is_not_treated_as_missing_recovery() {
        let (sandbox,root,scope)=fixture();let data=root.join("Data");let saved=root.join("SavedData");
        fs::rename(&data,&saved).unwrap();fs::write(&data,b"Data file fixture").unwrap();let before=snapshot(&sandbox);
        assert!(validate_data_directory(&root).is_err());assert!(validate_removal_root(&root).is_err());
        for remove_cable in [false,true] {assert!(uninstall_coordinated(&root,UninstallOptions{remove_cable,..Default::default()}, |_|panic!(), |_|panic!(), |_,_,_|panic!("official stage")).is_err());}
        assert_eq!(snapshot(&sandbox),before);fs::remove_file(&data).unwrap();assert!(validate_data_directory(&root).is_ok());fs::rename(&saved,&data).unwrap();assert!(validate_data_directory(&root).is_ok());
        drop(scope);fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn uninstall_recovery_read_error_blocks_both_cable_options_and_late_mutation() {
        use std::os::windows::fs::OpenOptionsExt;
        for remove_cable in [false,true] {
            let (sandbox,root,scope)=fixture();let marker=root.join("Data/recovery.json");
            fs::write(&marker,b"owned unreadable marker").unwrap();let before=snapshot(&sandbox);
            let registry=crate::platform::text(crate::platform::UNINSTALL_KEY,"InstallLocation").unwrap();
            let locked=fs::OpenOptions::new().read(true).share_mode(0).open(&marker).unwrap();
            assert_eq!(crate::cable_evidence::recovery(&root.join("Data")),crate::cable_evidence::Recovery::Unknown);
            assert!(validate_removal_root(&root).is_err());
            assert!(uninstall_coordinated(&root,UninstallOptions{remove_cable,..Default::default()}, |_|panic!("mutation"), |_|panic!("report"), |_,_,_|panic!("cable stage")).is_err());
            drop(locked);assert_eq!(snapshot(&sandbox),before);fs::remove_file(&marker).unwrap();
            let mut stage=false;let mut locked=None;
            assert!(uninstall_coordinated(&root,UninstallOptions{remove_cable,..Default::default()}, |_|panic!("mutation"), |_|{}, |_,_,_|{stage=true;fs::write(&marker,b"owned unreadable marker").unwrap();locked=Some(fs::OpenOptions::new().read(true).share_mode(0).open(&marker).unwrap());Outcome::ConfirmedAbsent}).is_err());
            drop(locked);assert!(stage);assert_eq!(snapshot(&sandbox),before);assert_eq!(crate::platform::text(crate::platform::UNINSTALL_KEY,"InstallLocation").unwrap(),registry);
            drop(scope);fs::remove_dir_all(sandbox).unwrap();
        }
    }
    #[test] fn every_non_success_cable_state_preserves_app_data_registry_and_progress() {
        let (sandbox,root,scope)=fixture();let before=snapshot(&sandbox);let registry=crate::platform::text(crate::platform::UNINSTALL_KEY,"InstallLocation").unwrap();let startup=crate::platform::text(crate::platform::RUN_KEY,"MaxiSoundSet").unwrap();
        for outcome in [Outcome::RestartRequired,Outcome::Cancelled,Outcome::LaunchFailed,Outcome::ExitFailed,Outcome::StillPresent,Outcome::UnknownAfter,Outcome::PreflightBlocked,Outcome::PackageFailed,Outcome::SetupStillRunning] {
            for english in [false,true] {for delete_data in [false,true] {
                let mut progressed=false;let mut reported=vec![];
                let result=uninstall_coordinated(&root,UninstallOptions{delete_data,remove_cable:true,english}, |_|progressed=true, |event|reported.push(event), |_,selected,report|{assert!(selected);report(outcome);outcome});
                assert!(result.is_err());assert!(!progressed);assert_eq!(reported,[outcome]);assert_eq!(snapshot(&sandbox),before);assert_eq!(crate::platform::text(crate::platform::UNINSTALL_KEY,"InstallLocation").unwrap(),registry);assert_eq!(crate::platform::text(crate::platform::RUN_KEY,"MaxiSoundSet").unwrap(),startup);
            }}
        }
        // Clearing cable selection preserves ordinary real fixture uninstall semantics.
        uninstall(&root,false, |_|{}).unwrap();assert!(root.join("Data/settings.json").exists());assert!(root.join("unrelated.txt").exists());assert!(!root.join("MaxiSoundSet.exe").exists());
        drop(scope);fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn confirmed_cable_result_survives_app_failure_without_app_mutations() {
        let (sandbox,root,scope)=fixture();let before=snapshot(&sandbox);let mut reports=vec![];
        // A new recovery marker simulates a concurrent audio state change after
        // the cable coordinator confirms absence, before the app mutation stage.
        let result=uninstall_coordinated(&root,UninstallOptions{remove_cable:true,delete_data:true,..Default::default()}, |_|panic!("unexpected app progress"), |event|reports.push(event), |root,_,report|{report(Outcome::ConfirmedAbsent);fs::write(root.join("Data/recovery.json"),"{}").unwrap();Outcome::ConfirmedAbsent});
        assert!(result.is_err());assert_eq!(reports,[Outcome::ConfirmedAbsent]);fs::remove_file(root.join("Data/recovery.json")).unwrap();assert_eq!(snapshot(&sandbox),before);
        drop(scope);fs::remove_dir_all(sandbox).unwrap();
    }
    #[test] fn accepted_absence_then_app_uninstall_keeps_or_deletes_data_independently() {
        for delete_data in [false,true] {let (sandbox,root,scope)=fixture();let mut reports=vec![];
            uninstall_coordinated(&root,UninstallOptions{remove_cable:true,delete_data,..Default::default()}, |_|{},|event|reports.push(event), |_,_,report|{report(Outcome::ConfirmedAbsent);Outcome::ConfirmedAbsent}).unwrap();
            assert_eq!(reports,[Outcome::ConfirmedAbsent]);assert!(!root.join("MaxiSoundSet.exe").exists());assert_eq!(root.join("Data/settings.json").exists(),!delete_data);assert!(root.join("unrelated.txt").exists());assert!(crate::platform::text(crate::platform::UNINSTALL_KEY,"InstallLocation").unwrap().is_none());drop(scope);fs::remove_dir_all(sandbox).unwrap();
        }
    }
    #[test] fn invalid_root_or_recovery_never_enters_official_stage() {
        assert!(uninstall_coordinated(Path::new("relative"),UninstallOptions{remove_cable:true,..Default::default()}, |_|panic!(), |_|panic!(), |_,_,_|panic!("official stage entered")).is_err());
        let (sandbox,root,scope)=fixture();fs::write(root.join("Data/recovery.json"),"pending").unwrap();
        assert!(uninstall_coordinated(&root,UninstallOptions{remove_cable:true,..Default::default()}, |_|panic!(), |_|panic!(), |_,_,_|panic!("official stage entered")).is_err());
        drop(scope);fs::remove_dir_all(sandbox).unwrap();
    }
}
