//! Transfer a native POP mailbox backup and its configuration to or from cloud storage.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::http::{self, Request};
use crate::oauth;

const SETTINGS: &str = "settings.json";
const MAX_SETTINGS: usize = 16 * 1024;
const MAX_MAIL: u64 = 250 * 1024 * 1024 * 1024;
const GRAPH: &str = "https://graph.microsoft.com/v1.0";

pub enum Provider {
    OneDrive { login: String },
    Mega { login: String, password: String, otp: String },
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u8,
    email: String,
    retention_days: u32,
    database: String,
    sha256: String,
}

fn mailbox_name(email: &str) -> Result<String, String> {
    let email = email.trim();
    let safe = email.len() <= 240
        && mailcraft_model::addr::is_valid_email(email)
        && email.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b));
    safe.then(|| email.to_ascii_lowercase()).ok_or_else(|| "the mailbox address cannot be used as a backup folder name".into())
}

fn parse_manifest(bytes: &[u8], email: &str) -> Result<Manifest, String> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|_| "the backup settings are unreadable".to_string())?;
    let name = m.database.strip_suffix(".mailcraft").unwrap_or_default();
    if m.version != 1
        || !m.email.eq_ignore_ascii_case(email)
        || !(1..=30).contains(&m.retention_days)
        || name.is_empty()
        || name.len() > 80
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        || m.sha256.len() != 64
        || !m.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("the backup settings do not match this mailbox or backup format".into());
    }
    Ok(m)
}

fn sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() > MAX_MAIL {
        return Err(io::Error::other("the mailbox backup is too large"));
    }
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect());
        }
        digest.update(&buffer[..read]);
    }
}

/// `stage` belongs to a single transfer. Only the checked data file is handed to the importer.
pub fn download(
    provider: Provider,
    email: &str,
    root: &Path,
    open_url: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(PathBuf, u32), String> {
    let email = mailbox_name(email)?;
    let stage = root.join("backup-restore").join(oauth::secret_token().map_err(|e| e.to_string())?);
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let ready = stage.join("restored.mailcraft");
    let result = (|| {
        let remote = Remote::connect(provider, open_url)?;
        let mut folder = email.clone();
        let settings = match remote.settings(&folder)? {
            Some(settings) => settings,
            None => {
                folder = email.replace('@', ".");
                remote.settings(&folder)?.ok_or_else(|| "no backup was found for this mailbox".to_string())?
            }
        };
        let manifest = parse_manifest(&settings, &email)?;
        remote.get_file(&folder, &manifest.database, &ready)?;
        let actual = sha256(&ready).map_err(|e| e.to_string())?;
        if !actual.eq_ignore_ascii_case(&manifest.sha256) {
            return Err("the downloaded database failed its integrity check".into());
        }
        Ok((ready.clone(), manifest.retention_days))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&ready);
        let _ = fs::remove_dir(&stage);
    }
    result
}

/// Publish the new database first. Until the settings are replaced, recovery uses the last copy.
pub fn upload(
    provider: Provider,
    store: &mailcraft_store::Store,
    account: &mailcraft_model::AccountConfig,
    open_url: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let email = mailbox_name(&account.email)?;
    let suffix = oauth::secret_token().map_err(|e| e.to_string())?;
    let stage = store.root().join("backup-upload").join(&suffix);
    let database = format!("mail-{suffix}.mailcraft");
    let file = stage.join(&database);
    let settings_file = stage.join(SETTINGS);
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        store.snapshot_mailbox(&account.id, &file).map_err(|e| e.to_string())?;
        let manifest = Manifest {
            version: 1,
            email: email.clone(),
            retention_days: account.pop_keep_days.unwrap_or(30).clamp(1, 30),
            database: database.clone(),
            sha256: sha256(&file).map_err(|e| e.to_string())?,
        };
        let settings = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
        fs::write(&settings_file, &settings).map_err(|e| e.to_string())?;
        let remote = Remote::connect(provider, open_url)?;
        remote.put_files(&email, &file, &database, &settings_file, settings)
    })();
    let _ = fs::remove_file(&settings_file);
    let _ = fs::remove_file(&file);
    let _ = fs::remove_dir(&stage);
    result
}

enum Remote {
    Drive { provider: oauth::Provider, tokens: oauth::Tokens, root: String },
    Mega { login: String, pass: String, otp: String },
}

impl Remote {
    fn connect(provider: Provider, open_url: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<Remote, String> {
        match provider {
            Provider::OneDrive { login } => {
                let mut provider = oauth::provider("microsoft").ok_or_else(|| "OneDrive sign-in needs a registered Microsoft app".to_string())?;
                provider.scope = "https://graph.microsoft.com/Files.ReadWrite.AppFolder offline_access".into();
                let tokens = oauth::authorize(&provider, login.trim(), open_url, Duration::from_secs(180)).map_err(|e| e.to_string())?;
                let req = Request::get(&format!("{GRAPH}/me/drive/special/approot"), MAX_SETTINGS)
                    .header("Authorization", &format!("Bearer {}", tokens.access));
                let response = http::send(&req).map_err(|e| e.to_string())?;
                if !response.ok() {
                    return Err(format!("OneDrive refused access to the backup folder ({})", response.status));
                }
                let value: serde_json::Value =
                    serde_json::from_slice(&response.body).map_err(|_| "OneDrive sent an unreadable response".to_string())?;
                let id = value
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| "OneDrive did not identify the backup folder".to_string())?;
                Ok(Remote::Drive { provider, tokens, root: format!("{GRAPH}/me/drive/items/{}", http::pct(id)) })
            }
            Provider::Mega { login, password, otp } => {
                if login.trim().is_empty() || password.is_empty() || password.contains(['\r', '\n']) {
                    return Err("MEGA needs the cloud account's email and password".into());
                }
                Ok(Remote::Mega { login, pass: obscure(&password)?, otp })
            }
        }
    }

    fn settings(&self, folder: &str) -> Result<Option<Vec<u8>>, String> {
        match self {
            Remote::Drive { tokens, root, .. } => {
                let response = http::send(&drive_get(root, &tokens.access, folder, SETTINGS, MAX_SETTINGS)).map_err(|e| e.to_string())?;
                match response.status {
                    200 => Ok(Some(response.body)),
                    404 => Ok(None),
                    code => Err(format!("OneDrive could not read the backup settings ({code})")),
                }
            }
            Remote::Mega { .. } => {
                let mut child = self
                    .mega()
                    .args(["cat", "--count", "16385", &mega_path(folder, SETTINGS)])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(rclone_missing)?;
                let mut bytes = Vec::new();
                if let Some(out) = child.stdout.take() {
                    out.take(MAX_SETTINGS as u64 + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                }
                let status = child.wait().map_err(|e| e.to_string())?;
                match (status.success(), status.code()) {
                    (true, _) if bytes.len() <= MAX_SETTINGS => Ok(Some(bytes)),
                    (false, Some(3 | 4)) => Ok(None),
                    _ => Err("MEGA could not read the backup settings. Check the sign-in details and try again.".into()),
                }
            }
        }
    }

    fn get_file(&self, folder: &str, name: &str, destination: &Path) -> Result<(), String> {
        match self {
            Remote::Drive { tokens, root, .. } => {
                let max = usize::try_from(MAX_MAIL).unwrap_or(usize::MAX);
                let response = http::get_into(&drive_get(root, &tokens.access, folder, name, max), |head| {
                    if head.status == 200 { Ok(Some(File::create_new(destination)?)) } else { Ok(None) }
                })
                .map_err(|e| e.to_string())?;
                if response.status != 200 {
                    return Err(format!("OneDrive could not download the mailbox database ({})", response.status));
                }
            }
            Remote::Mega { .. } => {
                let status = self
                    .mega()
                    .args(["copyto", &mega_path(folder, name), "--max-transfer", "250Gi"])
                    .arg(destination)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_err(rclone_missing)?;
                if !status.success() {
                    return Err("MEGA could not download the mailbox database".into());
                }
            }
        }
        Ok(())
    }

    fn put_files(&self, folder: &str, file: &Path, name: &str, settings_file: &Path, settings: Vec<u8>) -> Result<(), String> {
        match self {
            Remote::Drive { provider, tokens, root } => {
                let access = &tokens.access;
                let body = serde_json::json!({"name": folder, "folder": {}, "@microsoft.graph.conflictBehavior": "fail"});
                let req = Request::post(&format!("{root}/children"), "application/json", body.to_string().into_bytes(), MAX_SETTINGS)
                    .header("Authorization", &format!("Bearer {access}"));
                let response = http::send(&req).map_err(|e| e.to_string())?;
                if !response.ok() && response.status != 409 {
                    return Err(format!("OneDrive could not create the mailbox folder ({})", response.status));
                }
                let item = format!("{root}:/{}/{}:", http::pct(folder), http::pct(name));
                drive_upload(access, &item, file)?;
                let renewed = if tokens.expired() {
                    let refresh = tokens.refresh.as_deref().ok_or_else(|| "OneDrive sign-in expired before the backup was published".to_string())?;
                    Some(oauth::refresh(provider, refresh).map_err(|e| e.to_string())?)
                } else {
                    None
                };
                let access = renewed.as_ref().map_or(access, |renewed| &renewed.access);
                let url = format!("{root}:/{}/{}:/content", http::pct(folder), SETTINGS);
                let response = http::send(&put(url, settings, "application/json").header("Authorization", &format!("Bearer {access}")))
                    .map_err(|e| e.to_string())?;
                if !response.ok() {
                    return Err(format!("OneDrive could not publish the new backup settings ({})", response.status));
                }
            }
            Remote::Mega { .. } => {
                self.mega_put(folder, name, file)?;
                self.mega_put(folder, SETTINGS, settings_file)?;
            }
        }
        Ok(())
    }

    fn mega_put(&self, folder: &str, name: &str, source: &Path) -> Result<(), String> {
        let status = self
            .mega()
            .arg("copyto")
            .arg(source)
            .arg(mega_path(folder, name))
            .arg("--ignore-times")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(rclone_missing)?;
        if !status.success() {
            return Err("MEGA could not upload the mailbox backup".into());
        }
        Ok(())
    }

    fn mega(&self) -> Command {
        let mut cmd = rclone();
        if let Remote::Mega { login, pass, otp } = self {
            cmd.env("RCLONE_MEGA_USER", login.trim()).env("RCLONE_MEGA_PASS", pass).env("RCLONE_MEGA_2FA", otp.trim());
        }
        cmd.args(["--contimeout", "20s", "--timeout", "2m", "--retries", "1"]);
        cmd
    }
}

fn put(url: String, body: Vec<u8>, content_type: &str) -> Request {
    Request { method: "PUT".into(), url, body, max: MAX_SETTINGS, ..Request::default() }.header("Content-Type", content_type)
}

fn drive_upload(access: &str, item: &str, path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size == 0 || size > MAX_MAIL {
        return Err("the mailbox backup has an unsupported size".into());
    }
    let req = Request::post(&format!("{item}/createUploadSession"), "application/json", b"{}".to_vec(), MAX_SETTINGS)
        .header("Authorization", &format!("Bearer {access}"));
    let response = http::send(&req).map_err(|e| e.to_string())?;
    if !response.ok() {
        return Err(format!("OneDrive could not start the mailbox upload ({})", response.status));
    }
    let json: serde_json::Value = serde_json::from_slice(&response.body).map_err(|_| "OneDrive sent an unreadable upload session".to_string())?;
    let upload = json
        .get("uploadUrl")
        .and_then(serde_json::Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .ok_or_else(|| "OneDrive did not return a secure upload URL".to_string())?;
    // OneDrive expects sequential ranges in multiples of 320 KiB up to the final fragment.
    const PART: u64 = 32 * 320 * 1024;
    let mut start = 0;
    while start < size {
        let end = (start + PART).min(size);
        let mut data = vec![0; usize::try_from(end - start).map_err(|e| e.to_string())?];
        file.read_exact(&mut data).map_err(|e| e.to_string())?;
        let req = put(upload.to_owned(), data, "application/octet-stream").header("Content-Range", &format!("bytes {start}-{}/{size}", end - 1));
        let result = http::send_public(&req).map_err(|_| "OneDrive's upload connection failed".to_string())?;
        let expected = if end == size { matches!(result.status, 200 | 201) } else { result.status == 202 };
        if !expected {
            return Err(format!("OneDrive refused the backup upload ({})", result.status));
        }
        start = end;
    }
    Ok(())
}

fn drive_get(root: &str, access: &str, folder: &str, name: &str, limit: usize) -> Request {
    Request::get(&format!("{root}:/{}/{}:/content", http::pct(folder), http::pct(name)), limit).header("Authorization", &format!("Bearer {access}"))
}

fn mega_path(folder: &str, name: &str) -> String {
    format!(":mega:MailCraft/{folder}/{name}")
}

fn rclone() -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new("rclone");
    command.args(["--config", if cfg!(windows) { "NUL" } else { "/dev/null" }]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

fn rclone_missing(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound { "MEGA backup requires rclone on this computer".into() } else { error.to_string() }
}

fn obscure(password: &str) -> Result<String, String> {
    let mut child =
        rclone().args(["obscure", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(rclone_missing)?;
    let mut stdin = child.stdin.take().ok_or_else(|| "cannot pass the password to rclone".to_string())?;
    writeln!(stdin, "{password}").map_err(|e| e.to_string())?;
    drop(stdin);
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let pass = String::from_utf8(output.stdout).map_err(|_| "rclone returned an invalid password".to_string())?;
    if !output.status.success() || pass.trim().is_empty() {
        return Err("rclone could not prepare the MEGA sign-in".into());
    }
    Ok(pass.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_settings_are_bound_to_one_mailbox_and_a_safe_filename() {
        let mut config = serde_json::json!({
            "version": 1, "email": "sales@example.com", "retention_days": 30,
            "database": "mail-123.mailcraft", "sha256": "a".repeat(64),
        });
        assert_eq!(mailbox_name(" SALES@EXAMPLE.COM ").unwrap(), "sales@example.com");
        assert!(mailbox_name("evil/path@example.com").is_err());
        assert!(parse_manifest(config.to_string().as_bytes(), "sales@example.com").is_ok());
        assert!(parse_manifest(config.to_string().as_bytes(), "billing@example.com").is_err());
        config["database"] = serde_json::json!("../other.mailcraft");
        assert!(parse_manifest(config.to_string().as_bytes(), "sales@example.com").is_err());
    }
}
