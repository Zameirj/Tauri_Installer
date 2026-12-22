//! Downloads the selected products one after another. Each file is fetched through a signed link
//! from the storage API and saved to a "Caseware Installer" folder in Downloads. Each archive is
//! then extracted with the bundled 7-Zip tool.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tauri::{AppHandle, Emitter, Manager};

use crate::applog;
use crate::update::{download, signed_url};

/// Storage endpoint that signs download links. Same service as the Installer's self-update.
const SIGNED_URL_ENDPOINT: &str = "https://api.prod.casewareafrica.com/api/awsStorage/get-signed-url";

/// 7-Zip console tool, compiled into the exe. A portable build is a single file, so it cannot rely
/// on a resources folder beside it.
const SEVEN_ZIP: &[u8] = include_bytes!("../resources/7za/7za.exe");

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItem {
    pub product_id: String,
    pub name: String,
    pub version: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Progress {
    product_id: String,
    index: usize,
    count: usize,
    downloaded: u64,
    total: Option<u64>,
}

/// Storage key for a product version, e.g. products/Caseware Connector/versions/2026.00.003/<id>.exe
pub fn storage_key(item: &DownloadItem) -> String {
    format!("products/{}/versions/{}/{}.exe", item.name, item.version, item.product_id)
}

/// Saved as the product id, which is already a safe file name.
fn file_name(item: &DownloadItem) -> String {
    format!("{}.exe", item.product_id)
}

/// One subfolder per product, named after the product. Windows folder names cannot hold these
/// characters, so they are replaced.
fn folder_name(item: &DownloadItem) -> String {
    item.name
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect::<String>()
        .trim_end_matches(['.', ' '])
        .to_string()
}

/// The archives are protected with the SHA-1 (hex) of the product id.
fn sfx_password(product_id: &str) -> String {
    format!("{:x}", Sha1::digest(product_id.as_bytes()))
}

/// Extracts `archive` into `dir` with the bundled 7-Zip tool. The archive is read, never run.
fn extract_archive(tool: &Path, archive: &Path, dir: &Path, password: &str) -> Result<(), String> {
    let mut command = Command::new(tool);
    command
        .arg("x")
        .arg("-y")
        .arg("-aoa")
        .arg("-bd")
        .arg(format!("-o{}", dir.display()))
        .arg(format!("-p{password}"))
        .arg(archive);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command.output().map_err(|e| format!("Could not start 7-Zip: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "The extraction failed (exit code {}): {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        ))
    }
}

/// Writes the embedded 7-Zip to the app's local data folder (once per size) and returns its path.
fn seven_zip_tool(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("No app data folder: {e}"))?
        .join("tools");
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let tool = dir.join("7za.exe");
    let current = fs::metadata(&tool).map(|m| m.len() == SEVEN_ZIP.len() as u64).unwrap_or(false);
    if !current {
        fs::write(&tool, SEVEN_ZIP).map_err(|e| format!("Could not write 7-Zip to {}: {e}", tool.display()))?;
    }
    Ok(tool)
}

/// Extracts each downloaded archive into its product folder, then deletes the archive.
/// Stops at the first failure and keeps that archive for inspection.
#[tauri::command]
pub async fn extract_products(app: AppHandle, items: Vec<DownloadItem>) -> Result<Vec<String>, String> {
    let folder = target_folder(&app)?;
    let tool = seven_zip_tool(&app)?;
    let mut extracted = Vec::with_capacity(items.len());

    for item in items {
        let dir = folder.join(folder_name(&item));
        let exe = dir.join(file_name(&item));
        applog::write(&format!("Extract started: {}", exe.display()));

        let password = sfx_password(&item.product_id);
        let (run_tool, run_exe, run_dir) = (tool.clone(), exe.clone(), dir.clone());
        let result = tauri::async_runtime::spawn_blocking(move || {
            extract_archive(&run_tool, &run_exe, &run_dir, &password)
        })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        if let Err(e) = result {
            applog::write(&format!("Extract failed: {} - {e}", item.name));
            return Err(format!("{}: {e}", item.name));
        }

        fs::remove_file(&exe).map_err(|e| format!("{}: could not delete the archive: {e}", item.name))?;
        applog::write(&format!("Extracted into {} and deleted the archive", dir.display()));
        extracted.push(dir.display().to_string());
    }
    applog::write("Extract finished");
    Ok(extracted)
}

/// The package.json in each product folder. Its "install" object says how to install the product.
#[derive(Deserialize)]
struct PackageJson {
    /// Replaces %VERSION% in install.args.
    #[serde(default)]
    version: String,
    install: InstallSpec,
}

#[derive(Deserialize)]
struct InstallSpec {
    exe: String,
    #[serde(default)]
    args: Vec<String>,
}

/// What a package's install section asks to start.
#[derive(Debug, PartialEq)]
enum Launch {
    /// An installer exe in the product folder, run with the package's args.
    Program { exe: PathBuf, args: Vec<String> },
    /// A file in the product folder opened through its Windows file type, e.g. a template .cwp
    /// that the Caseware Packager installs. Packages write this as `"exe": "cmd.exe"` with
    /// `"args": ["/C", "<file>"]`.
    Document(PathBuf),
}

/// A file name in the product folder that exists. Only a bare name is accepted, so a package cannot
/// point at a file elsewhere.
fn file_in(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(format!("The install must name a file in the product folder, not '{name}'"));
    }
    let path = dir.join(name);
    if !path.is_file() {
        return Err(format!("Could not find {}", path.display()));
    }
    Ok(path)
}

/// Works out what to start from the package's install section. %VERSION% in the args becomes the
/// package version. cmd.exe is the one program outside the folder that a package may name, and
/// only as "/C <file in the folder>": that opens the file and runs nothing else.
fn plan_install(dir: &Path, package: &PackageJson) -> Result<Launch, String> {
    let args: Vec<String> =
        package.install.args.iter().map(|a| a.replace("%VERSION%", &package.version)).collect();
    let name = package.install.exe.as_str();

    if name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd") {
        let file = match args.as_slice() {
            [flag, file] if flag.eq_ignore_ascii_case("/C") => file.trim_matches('"'),
            _ => return Err(format!("A cmd.exe install must be \"/C\" and a file name, not {args:?}")),
        };
        return file_in(dir, file).map(Launch::Document);
    }
    Ok(Launch::Program { exe: file_in(dir, name)?, args })
}

/// System cmd.exe, never one from PATH or the product folder.
fn system_cmd() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join("cmd.exe")
}

/// cmd.exe arguments that open `doc` through its file type, wait for the program that opens it,
/// and exit with that program's exit code. A plain `cmd /C <file>` neither waits nor copes with
/// spaces in the name, so `start /wait` is used, and `!errorlevel!` (delayed expansion) carries
/// the exit code out. Characters cmd would expand inside quotes are refused.
fn open_document_args(doc: &Path, dir: &Path) -> Result<Vec<String>, String> {
    let (doc, dir) = (doc.display().to_string(), dir.display().to_string());
    if let Some(bad) = [&doc, &dir].into_iter().find(|p| p.contains(['"', '%', '!'])) {
        return Err(format!("Cannot open a file whose path contains \", % or !: {bad}"));
    }
    Ok(vec![
        "/D".into(),
        "/V:ON".into(),
        "/C".into(),
        format!("\"start \"\" /D \"{dir}\" /wait \"{doc}\" & exit !errorlevel!\""),
    ])
}

fn is_template_package(doc: &Path) -> bool {
    doc.extension().is_some_and(|e| e.eq_ignore_ascii_case("cwp"))
}

/// Answers the Packager needs that template packages leave out of silentcwp._. For any setting
/// that silentcwp.ini does not give, the Packager shows that page of its wizard, so these are added
/// when missing. A value the package sets is always kept.
const SILENT_DEFAULTS: &[(&str, &str, &str)] = &[
    ("Global", "silent", "1"),
    // Asked when an older version of the template is installed: it is uninstalled, and the uninstall
    // is confirmed, so only the new version stays.
    ("FolderPage", "autoUninstall", "\"yes\""),
    ("FolderPage", "autoUninstallConfirm", "\"ok\""),
    // Asked when the template's folders or files already exist, e.g. on a reinstall.
    ("ExtractPage", "folderOverwrite", "\"merge\""),
    ("ExtractPage", "clientFileFolderOverwrite", "\"replace\""),
    ("ExtractPage", "fileOverwrite", "\"replace\""),
    ("ConfirmPage", "showOn", "\"never\""),
];

/// The name of an INI section header line, e.g. "FolderPage" for "[FolderPage]".
fn ini_section(line: &str) -> Option<&str> {
    line.trim().strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

/// The package's silent answers with every `SILENT_DEFAULTS` entry the package does not set added
/// to its section (or to a new section at the end).
fn complete_silent_answers(text: &str) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    for (section, key, value) in SILENT_DEFAULTS {
        let entry = format!("{key} = {value}");
        let Some(start) = lines.iter().position(|l| ini_section(l).is_some_and(|s| s.eq_ignore_ascii_case(section)))
        else {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.extend([format!("[{section}]"), entry]);
            continue;
        };
        let end = lines[start + 1..].iter().position(|l| ini_section(l).is_some()).map_or(lines.len(), |i| start + 1 + i);
        let is_set = lines[start + 1..end]
            .iter()
            .any(|l| l.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key)));
        if !is_set {
            // After the section's last entry, before the blank lines that separate it from the next.
            let at = (start + 1..end).rev().find(|&i| !lines[i].trim().is_empty()).map_or(start + 1, |i| i + 1);
            lines.insert(at, entry);
        }
    }
    lines.join(newline) + newline
}

/// The Caseware Packager installs a template without its wizard only when it finds silentcwp.ini
/// (EULA answer, install codes, folders) next to the .cwp, and only for the pages that file answers.
/// Template packages ship their answers as silentcwp._; they are written to silentcwp.ini with the
/// answers they leave out added (see `SILENT_DEFAULTS`). Without any answers the Packager would show
/// its wizard, so the install stops instead.
fn prepare_silent_template(dir: &Path) -> Result<(), String> {
    let answers = dir.join("silentcwp._");
    let ini = dir.join("silentcwp.ini");
    let source = if answers.is_file() {
        answers
    } else if ini.is_file() {
        ini.clone()
    } else {
        return Err(format!(
            "{} has no silentcwp._ or silentcwp.ini, so the template cannot install silently",
            dir.display()
        ));
    };
    let bytes = fs::read(&source).map_err(|e| format!("Could not read {}: {e}", source.display()))?;
    let completed: Vec<u8> = if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        bytes // UTF-16: kept as the package wrote it
    } else {
        // Each byte maps to one char and back, so the package's own text is kept byte for byte
        // whatever its code page; only ASCII lines are added.
        let text: String = bytes.iter().map(|&b| b as char).collect();
        complete_silent_answers(&text).chars().map(|c| c as u8).collect()
    };
    fs::write(&ini, completed).map_err(|e| format!("Could not write {}: {e}", ini.display()))
}

/// Runs the product's install as its package.json describes (see `plan_install`) and waits for it
/// to finish.
fn run_silent_install(dir: &Path) -> Result<(), String> {
    let path = dir.join("package.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let package: PackageJson =
        serde_json::from_str(&text).map_err(|e| format!("{} has no valid install section: {e}", path.display()))?;

    // Always elevated: the products install for all users, which needs administrator rights, and
    // not every installer declares that in its manifest (the Data Store tool fails with 1925 without it).
    let code = match plan_install(dir, &package)? {
        Launch::Program { exe, args } => run_elevated(&exe, &args, dir, false)?,
        Launch::Document(doc) => {
            if is_template_package(&doc) {
                prepare_silent_template(dir)?;
            }
            // Hidden: the window is only cmd waiting for the program it opened.
            run_elevated(&system_cmd(), &open_document_args(&doc, dir)?, dir, true)?
        }
    };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("The installer finished with exit code {code}"))
    }
}

/// Single-quoted PowerShell string literal.
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Starts the installer with the "runas" verb and waits for it. Returns its exit code. Built apps
/// already run elevated (see build.rs), so there is no UAC prompt; dev builds prompt for each install.
/// `hidden` starts it without a window. Only for a helper such as cmd: an installer's own window
/// could be hidden with it.
#[cfg(windows)]
fn run_elevated(exe: &Path, args: &[String], dir: &Path, hidden: bool) -> Result<i32, String> {
    // Start-Process joins the list with spaces and does not add quotes, so an argument with spaces
    // (e.g. "/V /qb REBOOT=...") is wrapped in double quotes here to reach the installer as one token.
    let arg_list = args
        .iter()
        .map(|a| if a.contains(' ') && !a.starts_with('"') { ps_quote(&format!("\"{a}\"")) } else { ps_quote(a) })
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "$p = Start-Process -FilePath {} -ArgumentList @({}) -WorkingDirectory {}{} -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        ps_quote(&exe.display().to_string()),
        arg_list,
        ps_quote(&dir.display().to_string()),
        if hidden { " -WindowStyle Hidden" } else { "" },
    );
    let mut command = Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let status = command
        .status()
        .map_err(|e| format!("Could not start PowerShell to run {}: {e}", exe.display()))?;
    status.code().ok_or_else(|| format!("{} did not finish", exe.display()))
}

#[cfg(not(windows))]
fn run_elevated(exe: &Path, _args: &[String], _dir: &Path, _hidden: bool) -> Result<i32, String> {
    Err(format!("{} needs administrator rights", exe.display()))
}

/// Progress of one product's install, sent to the UI as "install-progress".
/// status: "installing" when it starts, then "installed" or "failed".
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct InstallProgress {
    product_id: String,
    index: usize,
    count: usize,
    status: &'static str,
    message: Option<String>,
}

/// Runs the silent install for each selected product, in order. Stops at the first failure.
#[tauri::command]
pub async fn install_products(app: AppHandle, items: Vec<DownloadItem>) -> Result<(), String> {
    let folder = target_folder(&app)?;
    let count = items.len();

    for (index, item) in items.iter().enumerate() {
        let emit = |status: &'static str, message: Option<String>| {
            let _ = app.emit(
                "install-progress",
                InstallProgress { product_id: item.product_id.clone(), index, count, status, message },
            );
        };
        let dir = folder.join(folder_name(item));
        applog::write(&format!("Install started: {}", dir.display()));
        emit("installing", None);

        let run_dir = dir.clone();
        let result = tauri::async_runtime::spawn_blocking(move || run_silent_install(&run_dir))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        if let Err(e) = result {
            applog::write(&format!("Install failed: {} - {e}", item.name));
            emit("failed", Some(e.clone()));
            return Err(format!("{}: {e}", item.name));
        }
        applog::write(&format!("Installed {}", item.name));
        emit("installed", None);
    }
    applog::write("Install finished");
    Ok(())
}

fn target_folder(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().download_dir().map_err(|e| format!("No Downloads folder: {e}"))?;
    let folder = dir.join("Caseware Installer");
    fs::create_dir_all(&folder).map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
    Ok(folder)
}

/// One entry in myapps.json, which lists the downloaded products.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledApp {
    pub product_id: String,
    pub version: String,
    pub name: String,
}

/// Adds the downloaded products to myapps.json in the Caseware Installer folder. An entry with the
/// same product id is replaced, so the file keeps one entry per product.
fn read_myapps(folder: &Path) -> Vec<InstalledApp> {
    fs::read_to_string(folder.join("myapps.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Products downloaded and waiting for install, from myapps.json.
#[tauri::command]
pub fn pending_apps(app: AppHandle) -> Result<Vec<InstalledApp>, String> {
    let folder = target_folder(&app)?;
    Ok(read_myapps(&folder))
}

fn write_myapps(folder: &Path, items: &[DownloadItem]) -> Result<(), String> {
    let path = folder.join("myapps.json");
    let mut apps = read_myapps(folder);
    for item in items {
        let entry = InstalledApp {
            product_id: item.product_id.clone(),
            version: item.version.clone(),
            name: item.name.clone(),
        };
        match apps.iter_mut().find(|a| a.product_id == entry.product_id) {
            Some(existing) => *existing = entry,
            None => apps.push(entry),
        }
    }
    let text = serde_json::to_string_pretty(&apps).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("Could not write {}: {e}", path.display()))
}

/// Where the downloads went: the Caseware Installer folder and each saved file.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadOutcome {
    pub folder: String,
    pub files: Vec<String>,
}

/// Downloads every item in order. Stops at the first failure and reports which product failed.
#[tauri::command]
pub async fn download_products(app: AppHandle, items: Vec<DownloadItem>) -> Result<DownloadOutcome, String> {
    let folder = target_folder(&app)?;
    let count = items.len();
    let mut saved = Vec::with_capacity(count);

    applog::write(&format!("Download started: {count} product(s)"));
    for (index, item) in items.iter().enumerate() {
        let key = storage_key(item);
        applog::write(&format!("Download {}/{count}: {key}", index + 1));
        let url = signed_url(SIGNED_URL_ENDPOINT, &key).await.map_err(|e| {
            applog::write(&format!("Download failed (signed link): {} - {e}", item.name));
            format!("{}: {e}", item.name)
        })?;

        let dir = folder.join(folder_name(item));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("{}: could not create {}: {e}", item.name, dir.display()))?;
        let dest = dir.join(file_name(item));
        let handle = app.clone();
        let product_id = item.product_id.clone();
        let result = download(&url, &dest, None, move |downloaded, total| {
            let _ = handle.emit(
                "download-progress",
                Progress { product_id: product_id.clone(), index, count, downloaded, total },
            );
        })
        .await;

        if let Err(e) = result {
            let _ = fs::remove_file(&dest);
            applog::write(&format!("Download failed: {} - {e}", item.name));
            return Err(format!("{}: {e}", item.name));
        }
        applog::write(&format!("Saved {}", dest.display()));
        saved.push(dest.display().to_string());
    }
    if let Err(e) = write_myapps(&folder, &items) {
        applog::write(&format!("Could not update myapps.json: {e}"));
    }
    applog::write("Download finished");
    Ok(DownloadOutcome { folder: folder.display().to_string(), files: saved })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, version: &str) -> DownloadItem {
        DownloadItem {
            product_id: "abc-123".into(),
            name: name.into(),
            version: version.into(),
        }
    }

    #[test]
    fn builds_the_storage_key_from_name_version_and_id() {
        assert_eq!(
            storage_key(&item("Caseware Connector", "2026.00.003")),
            "products/Caseware Connector/versions/2026.00.003/abc-123.exe"
        );
    }

    #[test]
    fn folder_is_named_after_the_product_without_forbidden_characters() {
        assert_eq!(
            folder_name(&item("SME (English) incl. XBRL", "1.0")),
            "SME (English) incl. XBRL"
        );
        assert_eq!(folder_name(&item("A/B:C.", "1.0")), "A_B_C");
    }

    #[test]
    fn myapps_keeps_one_entry_per_product_and_updates_it() {
        let dir = std::env::temp_dir().join(format!("myapps-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut first = item("Caseware Connector", "2026.00.003");
        write_myapps(&dir, std::slice::from_ref(&first)).unwrap();
        let mut other = item("SME (English) incl. XBRL", "2026_1 [Probe]hb");
        other.product_id = "def-456".into();
        write_myapps(&dir, std::slice::from_ref(&other)).unwrap();
        first.version = "2026.00.004".into();
        write_myapps(&dir, std::slice::from_ref(&first)).unwrap();

        let apps: Vec<InstalledApp> =
            serde_json::from_str(&fs::read_to_string(dir.join("myapps.json")).unwrap()).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].version, "2026.00.004");
        assert_eq!(apps[0].product_id, "abc-123");
        assert_eq!(apps[0].name, "Caseware Connector");
    }

    #[test]
    fn password_is_the_sha1_hex_of_the_product_id() {
        assert_eq!(
            sfx_password("s2j9syz1-cxhpknjr-k24q1adx-o26uu300"),
            "e0458f46eed76c5b6071d8f08c8b8e30854806cf"
        );
    }

    /// Runs a real silent install of one product from the Downloads folder. Opt-in and product-agnostic:
    /// set PRODUCT_FOLDER to the product's folder name under "Caseware Installer", then run
    /// `cargo test real_silent_install -- --ignored --nocapture`.
    /// Example (PowerShell): $env:PRODUCT_FOLDER = "Caseware Connector"
    #[test]
    #[ignore]
    fn real_silent_install_of_a_product() {
        let product = std::env::var("PRODUCT_FOLDER")
            .expect("set PRODUCT_FOLDER to the product's folder name, e.g. Caseware Connector");
        let dir = downloads_folder().join("Caseware Installer").join(&product);
        run_silent_install(&dir).expect("silent install failed");
    }

    fn downloads_folder() -> PathBuf {
        PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE is not set")).join("Downloads")
    }

    fn package(json: &str) -> PackageJson {
        serde_json::from_str(json).unwrap()
    }

    fn product_dir(test: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("plan-install-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for file in files {
            fs::write(dir.join(file), b"").unwrap();
        }
        dir
    }

    #[test]
    fn a_cmd_install_opens_the_versioned_file_in_the_folder() {
        let dir = product_dir("cmd", &["IFRS 2026_1 [Probe]he.cwp"]);
        let launch = plan_install(
            &dir,
            &package(r#"{"version":"2026_1 [Probe]he","install":{"exe":"cmd.exe","args":["/C","IFRS %VERSION%.cwp"]}}"#),
        )
        .unwrap();
        assert_eq!(launch, Launch::Document(dir.join("IFRS 2026_1 [Probe]he.cwp")));
    }

    #[test]
    fn a_cmd_install_must_be_slash_c_and_one_file_in_the_folder() {
        let dir = product_dir("cmd-bad", &["a.cwp"]);
        for args in [r#"["/K","a.cwp"]"#, r#"["/C","a.cwp","&","del","x"]"#, r#"["/C","..\\a.cwp"]"#, r#"["/C","b.cwp"]"#] {
            let json = format!(r#"{{"install":{{"exe":"cmd.exe","args":{args}}}}}"#);
            assert!(plan_install(&dir, &package(&json)).is_err(), "accepted {args}");
        }
    }

    #[test]
    fn a_program_install_runs_the_exe_in_the_folder_with_the_version_filled_in() {
        let dir = product_dir("exe", &["setup.exe"]);
        let launch = plan_install(
            &dir,
            &package(r#"{"version":"1.2","install":{"exe":"setup.exe","args":["/S","V=%VERSION%"]}}"#),
        )
        .unwrap();
        assert_eq!(launch, Launch::Program { exe: dir.join("setup.exe"), args: vec!["/S".into(), "V=1.2".into()] });
        assert!(plan_install(&dir, &package(r#"{"install":{"exe":"other.exe"}}"#)).is_err());
        assert!(plan_install(&dir, &package(r#"{"install":{"exe":"C:\\Windows\\notepad.exe"}}"#)).is_err());
    }

    #[test]
    fn a_template_gets_its_silent_answers_as_silentcwp_ini() {
        let dir = product_dir("silent", &["a.cwp"]);
        fs::write(dir.join("silentcwp._"), "[EULAPage]\nacceptEULA = \"yes\"\n").unwrap();
        prepare_silent_template(&dir).unwrap();
        let ini = fs::read_to_string(dir.join("silentcwp.ini")).unwrap();
        assert!(ini.starts_with("[EULAPage]\nacceptEULA = \"yes\"\n"), "{ini}");
        assert!(ini.contains("[FolderPage]\nautoUninstall = \"yes\"\nautoUninstallConfirm = \"ok\"\n"), "{ini}");

        let bare = product_dir("silent-missing", &["a.cwp"]);
        assert!(prepare_silent_template(&bare).is_err(), "would show the Packager wizard");
        assert!(is_template_package(Path::new("IFRS 1.CWP")) && !is_template_package(Path::new("a.msi")));
    }

    #[test]
    fn silent_answers_get_the_missing_pages_and_keep_the_packages_own() {
        let package = "[FolderPage]\r\nskipUseDefault = 1\r\nautoUninstall = \"yes\"\r\n\r\n\
                       [ExtractPage]\r\nshowErrors = 0\r\n\r\n[ConfirmPage]\r\nshowOn = \"error\"\r\n";
        assert_eq!(
            complete_silent_answers(package),
            "[FolderPage]\r\nskipUseDefault = 1\r\nautoUninstall = \"yes\"\r\nautoUninstallConfirm = \"ok\"\r\n\r\n\
             [ExtractPage]\r\nshowErrors = 0\r\nfolderOverwrite = \"merge\"\r\n\
             clientFileFolderOverwrite = \"replace\"\r\nfileOverwrite = \"replace\"\r\n\r\n\
             [ConfirmPage]\r\nshowOn = \"error\"\r\n\r\n[Global]\r\nsilent = 1\r\n"
        );
    }

    #[test]
    fn opening_a_document_waits_for_it_and_returns_its_exit_code() {
        let dir = Path::new(r"C:\Downloads\IFRS & More");
        assert_eq!(
            open_document_args(&dir.join("IFRS 1 [P].cwp"), dir).unwrap(),
            vec![
                "/D",
                "/V:ON",
                "/C",
                r#""start "" /D "C:\Downloads\IFRS & More" /wait "C:\Downloads\IFRS & More\IFRS 1 [P].cwp" & exit !errorlevel!""#,
            ]
        );
        assert!(open_document_args(Path::new(r"C:\x\100%.cwp"), Path::new(r"C:\x")).is_err());
    }

    #[test]
    fn names_the_file_after_the_product_id() {
        assert_eq!(
            file_name(&item("SME (English) incl. XBRL", "2026_1 [Probe]hb")),
            "abc-123.exe"
        );
    }
}
