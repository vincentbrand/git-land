//! `git land run --install` / `--uninstall`: the runner as a user service,
//! so it survives logouts and restarts.
//!
//! | Platform | File | Loaded with |
//! |---|---|---|
//! | macOS (launchd) | `~/Library/LaunchAgents/<label>.plist` | `launchctl bootstrap gui/<uid> <file>` |
//! | Linux (systemd) | `~/.config/systemd/user/<unit>.service` (`$XDG_CONFIG_HOME` respected) | `systemctl --user enable --now <unit>.service` |
//!
//! One service per repository: label and unit name end in a hash of the
//! repository's common git directory, so every worktree of a repository
//! installs (and replaces) the same file, and two repositories never
//! share one. The service runs `<absolute path of this binary> run` in
//! the repository's main checkout, restarts it when it fails, and gets a
//! `PATH` that holds the directories where `git`, `docker`, `act` and
//! `gh` were found at install time (service managers start programs with
//! a minimal `PATH`).
//!
//! The file contents come from the pure functions [`launchd_plist`] and
//! [`systemd_unit`] of a [`ServiceSpec`].
//!
//! What the service manager captures of stdout and stderr goes to
//! `~/Library/Logs/git-land/<hash>/` on macOS: launchd opens these files
//! itself, and in a repository below a folder macOS protects (`Documents`,
//! `Desktop`, `Downloads`) it may not, and then the service never starts
//! and says so nowhere. On Linux they are in the state directory.
//!
//! What was installed is recorded in `<state-dir>/`[`RECORD_FILE`]. The
//! name of the service comes from the path of the repository, so after the
//! repository was moved the record is what finds the old one. A copy of a
//! repository has the record of the original: the service of another
//! location is only removed when no repository is there any more, and only
//! a file of ours in the service directory is ever deleted.
//!
//! # Environment (for tests and unusual setups)
//!
//! - `GIT_LAND_SERVICE_DIR`: write the file into this directory instead
//!   of the user's service directory. Implies "do not load": a service
//!   manager only looks in its own directories.
//! - `GIT_LAND_SERVICE_NO_LOAD=1`: write (or remove) the file but do not
//!   call `launchctl` / `systemctl`.
//! - `GIT_LAND_SERVICE_KIND=launchd|systemd`: which kind of file to
//!   write, instead of the platform's. Only together with
//!   `GIT_LAND_SERVICE_DIR`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::context::Context;
use crate::error::{one_line, Error, Result};
use crate::repo::Repo;

/// Every launchd label and every systemd unit of this tool starts so.
const LABEL_PREFIX: &str = "com.git-land.";
const UNIT_PREFIX: &str = "git-land-";

pub const ENV_SERVICE_DIR: &str = "GIT_LAND_SERVICE_DIR";
pub const ENV_NO_LOAD: &str = "GIT_LAND_SERVICE_NO_LOAD";
pub const ENV_SERVICE_KIND: &str = "GIT_LAND_SERVICE_KIND";

/// In the state directory: the service file that was installed.
pub const RECORD_FILE: &str = "service.json";

/// Variables that change what `gh`, `docker` or git-land do and that a
/// service does not get. Their values can be secrets, so they are not
/// copied into the service file.
const NOT_PASSED_ON: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GH_HOST",
    "GH_CONFIG_DIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
];

/// Folders in the home directory that macOS lets a program read only after
/// the user allowed it.
const PROTECTED_FOLDERS: &[&str] = &["Documents", "Desktop", "Downloads"];

/// Directories every service gets at the end of its `PATH`.
const STANDARD_PATH: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// Which service manager a file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Launchd,
    Systemd,
}

impl Kind {
    /// The service manager of the platform the binary was built for.
    pub fn native() -> Kind {
        if cfg!(target_os = "macos") {
            Kind::Launchd
        } else {
            Kind::Systemd
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Launchd => "launchd",
            Kind::Systemd => "systemd",
        }
    }
}

/// Everything a service file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    /// launchd label, e.g. `com.git-land.myrepo.1a2b3c4d5e6f`.
    pub label: String,
    /// systemd unit name without `.service`, e.g. `git-land-1a2b3c4d5e6f`.
    pub unit: String,
    /// Human-readable description.
    pub description: String,
    /// Absolute path of the binary.
    pub program: PathBuf,
    /// Its arguments (`run`).
    pub args: Vec<String>,
    /// The repository checkout the runner works in.
    pub working_dir: PathBuf,
    /// Where the service manager sends stdout and stderr.
    pub stdout: PathBuf,
    pub stderr: PathBuf,
    /// Value of `PATH`.
    pub path_env: String,
}

impl ServiceSpec {
    /// The spec for the repository of `ctx`, with this binary and the
    /// tools found on the current `PATH`.
    pub fn for_repo(ctx: &Context, kind: Kind) -> Result<ServiceSpec> {
        let program = std::env::current_exe()
            .map_err(|err| Error::io("cannot find the path of the git-land binary", err))?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let tools = [
            PathBuf::from("git"),
            PathBuf::from("docker"),
            ctx.act_binary(),
            ctx.gh_binary(),
        ];
        Ok(ServiceSpec::new(
            &ctx.repo.common_dir,
            &main_checkout(&ctx.repo),
            &output_dir(ctx, kind),
            &program,
            &path_env(&tools, &std::env::split_paths(&path).collect::<Vec<_>>()),
        ))
    }

    /// The spec from its parts; pure.
    pub fn new(
        common_dir: &Path,
        working_dir: &Path,
        logs_dir: &Path,
        program: &Path,
        path_env: &str,
    ) -> ServiceSpec {
        let hash = repo_hash(common_dir);
        let name = working_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let slug = slug(&name);
        ServiceSpec {
            label: if slug.is_empty() {
                format!("{LABEL_PREFIX}{hash}")
            } else {
                format!("{LABEL_PREFIX}{slug}.{hash}")
            },
            unit: format!("{UNIT_PREFIX}{hash}"),
            description: format!("git-land runner for {}", working_dir.display()),
            program: program.to_path_buf(),
            args: vec!["run".to_string()],
            working_dir: working_dir.to_path_buf(),
            stdout: logs_dir.join("runner.stdout.log"),
            stderr: logs_dir.join("runner.stderr.log"),
            path_env: path_env.to_string(),
        }
    }

    /// File name of the service file.
    pub fn file_name(&self, kind: Kind) -> String {
        match kind {
            Kind::Launchd => format!("{}.plist", self.label),
            Kind::Systemd => format!("{}.service", self.unit),
        }
    }

    /// The file's content.
    pub fn render(&self, kind: Kind) -> String {
        match kind {
            Kind::Launchd => launchd_plist(self),
            Kind::Systemd => systemd_unit(self),
        }
    }
}

/// Where the service manager's copies of stdout and stderr go; see the
/// module documentation.
fn output_dir(ctx: &Context, kind: Kind) -> PathBuf {
    match (kind, std::env::var_os("HOME").filter(|v| !v.is_empty())) {
        (Kind::Launchd, Some(home)) => PathBuf::from(home)
            .join("Library")
            .join("Logs")
            .join("git-land")
            .join(repo_hash(&ctx.repo.common_dir)),
        _ => ctx.state().logs_dir(),
    }
}

/// What may keep the service from working although `git land run` works in
/// this terminal.
fn warnings(spec: &ServiceSpec, kind: Kind) -> Vec<String> {
    let mut warnings = Vec::new();
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let (Kind::Launchd, Some(home)) = (kind, home) {
        let home = home.canonicalize().unwrap_or(home);
        for folder in PROTECTED_FOLDERS {
            let folder = home.join(folder);
            if spec.working_dir.starts_with(&folder) || spec.program.starts_with(&folder) {
                warnings.push(format!(
                    "macOS protects {}: a service may only read it after you allowed it. If `git land status` says that the runner is not running, give {} Full Disk Access (System Settings, Privacy & Security), or move the repository",
                    folder.display(),
                    spec.program.display()
                ));
            }
        }
    }
    let set: Vec<&str> = NOT_PASSED_ON
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        .collect();
    if !set.is_empty() {
        warnings.push(format!(
            "{} {} set in this terminal and the service does not get {}: log in with `gh auth login` and use a docker context instead",
            set.join(", "),
            if set.len() == 1 { "is" } else { "are" },
            if set.len() == 1 { "it" } else { "them" },
        ));
    }
    warnings
}

/// The service that was installed for this repository, wherever it was
/// then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    file: PathBuf,
    /// launchd label or systemd unit (with `.service`).
    name: String,
    /// The common git directory of the repository it was installed for.
    /// Missing in older records; then the service file says where it is.
    #[serde(default)]
    common_dir: Option<PathBuf>,
}

/// What became of the service of an earlier location.
enum Earlier {
    Removed,
    /// There is nothing to remove.
    Gone,
    /// Left alone, and why.
    Kept(String),
}

impl Record {
    fn of(ctx: &Context, spec: &ServiceSpec, target: &Target) -> Record {
        Record {
            common_dir: Some(ctx.repo.common_dir.clone()),
            file: target.dir.join(spec.file_name(target.kind)),
            name: match target.kind {
                Kind::Launchd => spec.label.clone(),
                Kind::Systemd => format!("{}.service", spec.unit),
            },
        }
    }

    fn path(ctx: &Context) -> PathBuf {
        ctx.state().root().join(RECORD_FILE)
    }

    fn load(ctx: &Context) -> Option<Record> {
        let text = std::fs::read_to_string(Record::path(ctx)).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn save(&self, ctx: &Context) -> Result<()> {
        let path = Record::path(ctx);
        let text = serde_json::to_string(self)
            .map_err(|err| Error::other(format!("cannot encode {RECORD_FILE}: {err}")))?;
        std::fs::write(&path, text).map_err(|err| Error::path("write", &path, err))
    }

    /// Remove the service of the place this repository was in before, if
    /// that is what it is.
    fn remove_earlier(&self, ctx: &Context, target: &Target) -> Result<Earlier> {
        // The record is a file anybody may have edited or copied: only a
        // name this tool gives, directly in the service directory.
        let name = self.file.file_name().and_then(|name| name.to_str());
        let service = name.and_then(|name| service_of_file(name, target.kind));
        let in_place = self
            .file
            .parent()
            .is_some_and(|dir| same_dir(dir, &target.dir));
        let Some(service) = service.filter(|_| in_place) else {
            return Ok(Earlier::Kept(
                "it is not a git-land service in this service directory".to_string(),
            ));
        };
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Earlier::Gone),
            Err(err) => return Err(Error::path("read", &self.file, err)),
        };
        let place = self
            .common_dir
            .clone()
            .or_else(|| working_dir_in(&text, target.kind));
        let Some(place) = place else {
            return Ok(Earlier::Kept(
                "it does not say which repository it is for".to_string(),
            ));
        };
        // An alias of this repository (a symlink where it was) is not
        // another one.
        let here = place
            .canonicalize()
            .is_ok_and(|real| real == ctx.repo.common_dir || real == main_checkout(&ctx.repo));
        if !here && !is_gone(&place) {
            return Ok(Earlier::Kept(format!(
                "it belongs to the repository at {}",
                place.display()
            )));
        }
        let own = Record {
            file: self.file.clone(),
            name: service,
            common_dir: None,
        };
        Ok(if own.remove(target.kind, target.load)? {
            Earlier::Removed
        } else {
            Earlier::Gone
        })
    }

    /// Stop the service (with `load`) and delete its file. False when
    /// there was no file.
    fn remove(&self, kind: Kind, load: bool) -> Result<bool> {
        if load {
            // Stopping what is not loaded fails; that is fine.
            let _ = match kind {
                Kind::Launchd => user_id().and_then(|uid| {
                    manager(
                        "launchctl",
                        &["bootout", &format!("gui/{uid}/{}", self.name)],
                    )
                }),
                Kind::Systemd => manager("systemctl", &["--user", "disable", "--now", &self.name]),
            };
        }
        match std::fs::remove_file(&self.file) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(Error::path("remove", &self.file, err)),
        }
    }
}

/// The launchd label or systemd unit behind a file name this tool gives,
/// `None` for any other file.
fn service_of_file(name: &str, kind: Kind) -> Option<String> {
    let (prefix, extension) = match kind {
        Kind::Launchd => (LABEL_PREFIX, ".plist"),
        Kind::Systemd => (UNIT_PREFIX, ".service"),
    };
    let stem = name.strip_suffix(extension)?;
    let rest = stem.strip_prefix(prefix)?;
    let plain = !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
    plain.then(|| match kind {
        Kind::Launchd => stem.to_string(),
        Kind::Systemd => name.to_string(),
    })
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || a.canonicalize()
            .ok()
            .zip(b.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
}

/// The working directory a service file written by this tool names.
fn working_dir_in(text: &str, kind: Kind) -> Option<PathBuf> {
    let value = match kind {
        Kind::Launchd => {
            let (_, rest) = text.split_once("<key>WorkingDirectory</key>")?;
            let (_, rest) = rest.split_once("<string>")?;
            let (value, _) = rest.split_once("</string>")?;
            value
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&")
        }
        Kind::Systemd => text
            .lines()
            .find_map(|line| line.strip_prefix("WorkingDirectory="))?
            .replace("%%", "%"),
    };
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// Is there really nothing at `path` any more? A volume that is not
/// mounted right now, or a directory that cannot be read, is not "gone".
fn is_gone(path: &Path) -> bool {
    match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        _ => return false,
    }
    // Below these every first directory (or second: `/media/<user>/disk`)
    // is a mount point.
    let mounted = ["/Volumes", "/media", "/run/media", "/mnt", "/net"]
        .iter()
        .find_map(|root| path.strip_prefix(root).ok().map(|rest| (root, rest)));
    let missing_mount = mounted.is_some_and(|(root, rest)| {
        let mut dir = PathBuf::from(root);
        rest.components().take(2).any(|part| {
            dir.push(part);
            dir != path && dir.symlink_metadata().is_err()
        })
    });
    !missing_mount
}

/// The checkout a service works in: the main checkout when the repository
/// has one (a linked worktree may be removed at any time), else the
/// worktree the command was started in.
pub(crate) fn main_checkout(repo: &Repo) -> PathBuf {
    let common = &repo.common_dir;
    match (common.file_name(), common.parent()) {
        (Some(name), Some(parent)) if name == ".git" && parent.is_dir() => parent.to_path_buf(),
        _ => repo.worktree_root.clone(),
    }
}

/// Twelve hex digits that identify a repository by the path of its common
/// git directory (FNV-1a; stable across versions and platforms).
pub fn repo_hash(common_dir: &Path) -> String {
    let hash = common_dir
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("{:012x}", hash & 0xffff_ffff_ffff)
}

/// A directory name as part of a launchd label: lowercase letters, digits
/// and single dashes.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').chars().take(40).collect()
}

/// The `PATH` for the service: the directory of every tool (found on
/// `search` when it is a bare name, its own directory when it is a path),
/// then the standard directories. Each directory once, in that order.
/// Directories that contain a `:` cannot be part of a `PATH` and are left
/// out.
pub fn path_env(tools: &[PathBuf], search: &[PathBuf]) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if dir.is_absolute() && !dir.to_string_lossy().contains(':') && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    for tool in tools {
        if tool.components().count() > 1 {
            if let Some(parent) = tool.parent() {
                push(parent.to_path_buf());
            }
        } else if let Some(dir) = search.iter().find(|dir| dir.join(tool).is_file()) {
            push(dir.clone());
        }
    }
    for dir in STANDARD_PATH {
        push(PathBuf::from(dir));
    }
    dirs.iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

fn xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// The launchd user agent: started at login (`RunAtLoad`), restarted
/// whenever it ends with an error or is killed (`KeepAlive` /
/// `SuccessfulExit = false`; a runner that was asked to stop exits 0 and
/// stays stopped), at most every 30 seconds. It gets 60 seconds to stop
/// before launchd kills it (the runner ends a running `act` cleanly
/// first).
pub fn launchd_plist(spec: &ServiceSpec) -> String {
    let path = |path: &Path| xml(&path.to_string_lossy());
    let mut arguments = format!("        <string>{}</string>\n", path(&spec.program));
    for arg in &spec.args {
        arguments.push_str(&format!("        <string>{}</string>\n", xml(arg)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>WorkingDirectory</key>
    <string>{working_dir}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>ExitTimeOut</key>
    <integer>60</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
</dict>
</plist>
"#,
        label = xml(&spec.label),
        working_dir = path(&spec.working_dir),
        path_env = xml(&spec.path_env),
        stdout = path(&spec.stdout),
        stderr = path(&spec.stderr),
    )
}

/// A value inside double quotes in a systemd unit: `\` and `"` escaped
/// for the quoting, `%` doubled (specifiers) and, in `ExecStart` only
/// (`exec`), `$` doubled (variable expansion).
fn systemd_quoted(text: &str, exec: bool) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' if exec => quoted.push_str("$$"),
            '\n' => quoted.push_str("\\n"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// A path as the whole value of a setting that takes one path
/// (`WorkingDirectory=`, `StandardOutput=append:`): spaces are fine
/// there, only specifiers need escaping.
fn systemd_path(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

/// The systemd user unit: restarted when it fails (`Restart=on-failure`),
/// enabled for `default.target`.
pub fn systemd_unit(spec: &ServiceSpec) -> String {
    let mut exec = systemd_quoted(&spec.program.to_string_lossy(), true);
    for arg in &spec.args {
        exec.push(' ');
        exec.push_str(&systemd_quoted(arg, true));
    }
    format!(
        "[Unit]\n\
         Description={description}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         WorkingDirectory={working_dir}\n\
         Environment={path_env}\n\
         Restart=on-failure\n\
         RestartSec=30\n\
         TimeoutStopSec=60\n\
         StandardOutput=append:{stdout}\n\
         StandardError=append:{stderr}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        description = spec.description.replace('%', "%%").replace('\n', " "),
        working_dir = systemd_path(&spec.working_dir),
        path_env = systemd_quoted(&format!("PATH={}", spec.path_env), false),
        stdout = systemd_path(&spec.stdout),
        stderr = systemd_path(&spec.stderr),
    )
}

/// Where and how to install, decided from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: Kind,
    pub dir: PathBuf,
    /// Call `launchctl` / `systemctl` after writing or before removing.
    pub load: bool,
}

impl Target {
    pub fn from_env() -> Result<Target> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let custom_dir = var(ENV_SERVICE_DIR).map(PathBuf::from);
        let kind = match (var(ENV_SERVICE_KIND), &custom_dir) {
            (None, _) => Kind::native(),
            (Some(_), None) => {
                return Err(Error::other(format!(
                    "{ENV_SERVICE_KIND} only works together with {ENV_SERVICE_DIR}"
                )))
            }
            (Some(kind), Some(_)) => match kind.to_string_lossy().as_ref() {
                "launchd" => Kind::Launchd,
                "systemd" => Kind::Systemd,
                other => {
                    return Err(Error::other(format!(
                        "invalid {ENV_SERVICE_KIND} value `{other}`: expected launchd or systemd"
                    )))
                }
            },
        };
        let no_load = var(ENV_NO_LOAD).is_some_and(|value| value != "0");
        let load = custom_dir.is_none() && !no_load;
        let dir = match custom_dir {
            Some(dir) => dir,
            None => default_dir(kind)?,
        };
        Ok(Target { kind, dir, load })
    }
}

fn default_dir(kind: Kind) -> Result<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = || var("HOME").ok_or_else(|| Error::other("HOME is not set"));
    Ok(match kind {
        Kind::Launchd => home()?.join("Library").join("LaunchAgents"),
        Kind::Systemd => match var("XDG_CONFIG_HOME") {
            Some(config) => config.join("systemd").join("user"),
            None => home()?.join(".config").join("systemd").join("user"),
        },
    })
}

/// The commands a person types to start and stop the service by hand.
pub fn load_command(spec: &ServiceSpec, kind: Kind, file: &Path) -> String {
    match kind {
        Kind::Launchd => format!(
            "launchctl bootstrap gui/$(id -u) {}",
            shell_quote(&file.to_string_lossy())
        ),
        Kind::Systemd => format!(
            "systemctl --user daemon-reload && systemctl --user enable --now {}.service",
            spec.unit
        ),
    }
}

pub fn unload_command(spec: &ServiceSpec, kind: Kind) -> String {
    match kind {
        Kind::Launchd => format!("launchctl bootout gui/$(id -u)/{}", spec.label),
        Kind::Systemd => format!("systemctl --user disable --now {}.service", spec.unit),
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `git land run --install`.
pub fn install(ctx: &Context) -> Result<()> {
    let target = Target::from_env()?;
    let spec = ServiceSpec::for_repo(ctx, target.kind)?;
    // The service manager opens the output files itself and does not
    // create their directory.
    ctx.state().ensure()?;
    if let Some(dir) = spec.stdout.parent() {
        std::fs::create_dir_all(dir).map_err(|err| Error::path("create", dir, err))?;
    }
    let record = Record::of(ctx, &spec, &target);
    if let Some(old) = Record::load(ctx).filter(|old| *old != record) {
        // Installed when the repository was somewhere else, or this is a
        // copy.
        match old.remove_earlier(ctx, &target)? {
            Earlier::Removed => println!(
                "service: {} (removed, the repository was moved)",
                old.file.display()
            ),
            Earlier::Kept(why) => {
                println!("service: {} (left alone: {why})", old.file.display());
            }
            Earlier::Gone => {}
        }
    }
    std::fs::create_dir_all(&target.dir).map_err(|err| Error::path("create", &target.dir, err))?;
    let file = target.dir.join(spec.file_name(target.kind));
    let content = spec.render(target.kind);
    record.save(ctx)?;
    let unchanged = std::fs::read_to_string(&file).is_ok_and(|old| old == content);
    if !unchanged {
        let tmp = target.dir.join(format!(
            ".{}.{}.tmp",
            spec.file_name(target.kind),
            std::process::id()
        ));
        std::fs::write(&tmp, &content).map_err(|err| Error::path("write", &tmp, err))?;
        std::fs::rename(&tmp, &file).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            Error::path("write", &file, err)
        })?;
    }
    println!(
        "service: {} ({})",
        file.display(),
        if unchanged { "unchanged" } else { "written" }
    );
    println!(
        "log:     {}",
        ctx.state().logs_dir().join(super::log::FILE_NAME).display()
    );
    if let Some(dir) = spec.stdout.parent() {
        println!("output:  {}", dir.display());
    }
    for warning in warnings(&spec, target.kind) {
        println!("warning: {warning}");
    }
    let load = load_command(&spec, target.kind, &file);
    let unload = unload_command(&spec, target.kind);
    if target.load {
        match target.kind {
            Kind::Launchd => {
                let domain = format!("gui/{}", user_id()?);
                // Replace a loaded older version; "not loaded" is fine.
                let _ = manager(
                    "launchctl",
                    &["bootout", &format!("{domain}/{}", spec.label)],
                );
                manager(
                    "launchctl",
                    &["bootstrap", &domain, &file.to_string_lossy()],
                )?;
            }
            Kind::Systemd => {
                manager("systemctl", &["--user", "daemon-reload"])?;
                let unit = format!("{}.service", spec.unit);
                manager("systemctl", &["--user", "enable", &unit])?;
                manager("systemctl", &["--user", "restart", &unit])?;
            }
        }
        println!("loaded:  the runner is started now and at every login");
    } else {
        println!("not loaded. Start it with:");
        println!("  {load}");
    }
    println!("stop it with:");
    println!("  {unload}");
    println!("remove it with:");
    println!("  git land run --uninstall");
    Ok(())
}

/// `git land run --uninstall`.
pub fn uninstall(ctx: &Context) -> Result<()> {
    let target = Target::from_env()?;
    let spec = ServiceSpec::for_repo(ctx, target.kind)?;
    let current = Record::of(ctx, &spec, &target);
    // Also the one from before the repository was moved.
    let recorded = Record::load(ctx).filter(|old| *old != current);
    let found = current.remove(target.kind, target.load)?;
    if found {
        println!("service: {} (removed)", current.file.display());
    }
    let mut old_found = false;
    if let Some(old) = &recorded {
        match old.remove_earlier(ctx, &target)? {
            Earlier::Removed => {
                old_found = true;
                println!("service: {} (removed)", old.file.display());
            }
            Earlier::Kept(why) => {
                println!("service: {} (left alone: {why})", old.file.display());
            }
            Earlier::Gone => {}
        }
    }
    if !found && !old_found {
        println!("service: {} (not installed)", current.file.display());
    }
    let _ = std::fs::remove_file(Record::path(ctx));
    if target.load && target.kind == Kind::Systemd {
        let _ = manager("systemctl", &["--user", "daemon-reload"]);
    }
    if !target.load {
        println!("not unloaded. If it is running, stop it with:");
        println!("  {}", unload_command(&spec, target.kind));
        if let Some(old) = recorded.filter(|_| old_found) {
            println!(
                "  (and the one from before the repository was moved: {})",
                old.name
            );
        }
    }
    Ok(())
}

fn user_id() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|err| Error::io("cannot run `id -u`", err))?;
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
        Ok(uid)
    } else {
        Err(Error::other("`id -u` did not print a user id"))
    }
}

fn manager(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| Error::io(format!("cannot run {program}"), err))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::other(format!(
            "`{program} {}` failed: {}",
            args.join(" "),
            one_line(&String::from_utf8_lossy(&output.stderr))
        )))
    }
}
